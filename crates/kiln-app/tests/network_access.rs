//! The app's server as a real environment: other devices pair with it over its network address,
//! Settings lists and revokes them, and it coexists with a `kiln-server` on the same port.

use std::sync::Arc;
use std::time::Duration;

use kiln_app::backend::Backend as _;
use kiln_app::host::{HostOptions, Hosting, ServerControl};
use kiln_app::launch::{Launch, LaunchOptions, launch};
use kiln_app::model::network::{AddressKind, NetworkAccess};
use kiln_app::model::{Command, CreatedPairing, Update};
use kiln_app::network::{DESKTOP_SETTINGS_FILE, Exposure};
use kiln_client::connection::WsConnector;
use kiln_client::credentials::MemoryCredentialStore;
use kiln_client::environment::EnvironmentClient;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::supervisor::{BackoffPolicy, ConnectionState};
use kiln_protocol::auth::ClientDeviceType;
use kiln_protocol::peer::{McpClientAccess, PairingPurpose};
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use kiln_server::{App, ServerOptions};

/// One HTTP/1.1 request on a connection that stays open; the response head and body.
async fn keep_alive_get(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    stream
        .write_all(b"GET /.well-known/t3/environment HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buffer = vec![0; 64 * 1024];
    let read = within("a response", stream.read(&mut buffer))
        .await
        .unwrap();
    String::from_utf8_lossy(&buffer[..read]).into_owned()
}

async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn next<T>(
    rx: &async_channel::Receiver<Update>,
    what: &str,
    mut pick: impl FnMut(&Update) -> Option<T>,
) -> T {
    within(what, async {
        loop {
            let update = rx.recv().await.expect("backend closed");
            if let Some(found) = pick(&update) {
                return found;
            }
        }
    })
    .await
}

async fn network_where(
    rx: &async_channel::Receiver<Update>,
    what: &str,
    mut accept: impl FnMut(&NetworkAccess) -> bool,
) -> NetworkAccess {
    next(rx, what, |update| match update {
        Update::NetworkAccessChanged(network) if accept(network) => Some((**network).clone()),
        _ => None,
    })
    .await
}

fn options(home: &std::path::Path, exposure: Exposure) -> LaunchOptions {
    let mut options = LaunchOptions::new(home.to_path_buf());
    // Never the app's real port: tests share the machine with a running kiln-server.
    options.port = 0;
    options.exposure = Some(exposure);
    options
}

/// This machine's address on the network, as the app lists it; `None` on a machine without one
/// (then there is nothing to pair over).
fn network_address(network: &NetworkAccess) -> Option<String> {
    network
        .addresses
        .iter()
        .find(|address| address.kind != AddressKind::ThisMachine)
        .map(|address| address.url.clone())
}

async fn ready(client: &EnvironmentClient) {
    let mut changes = client.connection_state().subscribe();
    within("the connection to be ready", async {
        while client.connection_state().get() != ConnectionState::Ready {
            changes.changed().await;
        }
    })
    .await;
}

fn second_client() -> Arc<EnvironmentRegistry> {
    Arc::new(EnvironmentRegistry::new(
        Arc::new(MemoryCredentialStore::default()),
        Arc::new(WsConnector::default()),
        BackoffPolicy::default(),
    ))
}

async fn pairing(launched: &Launch, base_url: &str) -> CreatedPairing {
    let rx = launched.backend.subscribe();
    launched.backend.execute(Command::CreatePairingLink {
        base_url: base_url.to_owned(),
    });
    next(&rx, "the pairing link", |update| match update {
        Update::PairingLinkCreated(result) => Some(result.clone().expect("a pairing link")),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn a_second_client_pairs_over_the_network_address_and_can_be_revoked() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        options(home.path(), Exposure::NetworkAccessible),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    let network = network_where(&rx, "the local device in the list", |n| {
        n.devices.iter().any(|d| d.current)
    })
    .await;
    assert_eq!(network.hosting, Hosting::Embedded.into_model());
    assert!(network.remote_access);
    let Some(base_url) = network_address(&network) else {
        eprintln!("skipped: this machine has no network address besides loopback");
        launched.shutdown().await;
        return;
    };
    assert!(
        !base_url.contains("127.0.0.1"),
        "not the loopback address: {base_url}"
    );

    // A phone scans this: a link at the network address.
    let link = pairing(&launched, &base_url).await;
    assert!(
        link.url.starts_with(&format!("{base_url}/pair#token=")),
        "{}",
        link.url
    );
    assert!(link.app_link.starts_with("t3code://pair?pairingUrl="));
    // The unused code is listed, and goes when it is used.
    network_where(&rx, "the pending pairing", |n| n.pending.len() == 1).await;

    let phone = second_client();
    let client = phone
        .pair(
            &PairingTarget::parse(&link.url).unwrap(),
            &ClientIdentity {
                label: "Test phone".into(),
                device_type: ClientDeviceType::Mobile,
                os: Some("iOS".into()),
            },
        )
        .await
        .expect("pairing over the network address");
    assert!(client.record().base_url.starts_with(&base_url));
    ready(&client).await;
    assert_eq!(
        client.config().get().unwrap().environment.environment_id,
        launched.host.as_ref().unwrap().status().environment_id
    );

    // Settings lists it, connected, under its own name.
    let listed = network_where(&rx, "the phone in the list", |n| {
        n.pending.is_empty()
            && n.devices
                .iter()
                .any(|d| d.label == "Test phone" && d.connected)
    })
    .await;
    let phone_row = listed
        .devices
        .iter()
        .find(|d| d.label == "Test phone")
        .unwrap();
    assert_eq!(phone_row.device_type, "mobile");
    assert!(!phone_row.current);
    assert!(listed.devices.iter().any(|d| d.current));

    // Revoking it ends its session and its connection.
    launched.backend.execute(Command::RevokeDevice {
        session_id: phone_row.session_id.clone(),
    });
    network_where(&rx, "the phone to leave the list", |n| {
        n.devices.iter().all(|d| d.label != "Test phone")
    })
    .await;
    within("the phone to be disconnected", async {
        let mut changes = client.connection_state().subscribe();
        while client.connection_state().get() == ConnectionState::Ready {
            changes.changed().await;
        }
    })
    .await;
    launched.shutdown().await;
}

#[tokio::test]
async fn mcp_discovery_answers_on_the_network_address_and_another_machine_can_link_in() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        options(home.path(), Exposure::NetworkAccessible),
    )
    .await
    .unwrap();
    let host = launched.host.clone().unwrap();
    let status = host.status();
    let Some(base_url) = status
        .endpoints
        .iter()
        .find(|e| e.kind != kiln_app::network::EndpointKind::Loopback)
        .map(|e| e.url.clone())
    else {
        eprintln!("skipped: this machine has no network address besides loopback");
        launched.shutdown().await;
        return;
    };

    // OAuth discovery for outside agents names the address the request came in on...
    let http = reqwest::Client::new();
    let metadata: serde_json::Value = http
        .get(format!(
            "{base_url}/.well-known/oauth-protected-resource/mcp"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(metadata["resource"], format!("{base_url}/mcp"));
    // ...and `/mcp` answers a stranger with a challenge, not a refusal to talk.
    let unauthorized = http
        .post(format!("{base_url}/mcp"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);

    // Another machine (a second server) links to this one with a link code. T3 only links over
    // https, Tailscale or loopback (plain http on a LAN address is refused: it would send the
    // link's credentials in the clear), so this goes through loopback.
    let link_url = format!("http://127.0.0.1:{}", status.port);
    let other_home = tempfile::tempdir().unwrap();
    let mut other_options = ServerOptions::new(other_home.path().to_path_buf());
    other_options.host = "127.0.0.1".into();
    other_options.port = 0;
    let other = App::open(other_options).unwrap();
    let other_registry = other.default_registry();
    let other = other.serve(other_registry).await.unwrap();
    let registry = second_client();
    let code = issue_pairing_credential(other_home.path(), PairingOptions::default())
        .unwrap()
        .credential;
    let other_client = registry
        .pair(
            &PairingTarget::from_host_and_code(&other.local_addr().to_string(), &code).unwrap(),
            &ClientIdentity::default(),
        )
        .await
        .unwrap();
    ready(&other_client).await;
    let link_code = issue_pairing_credential(
        home.path(),
        PairingOptions {
            access: Some(McpClientAccess::ApprovalRequired),
            purpose: Some(PairingPurpose::PeerLink),
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential;
    let linked = other_client
        .call(
            "peerLinks.link",
            serde_json::json!({"url": link_url, "pairingCode": link_code,
                               "access": "approval-required"}),
        )
        .await
        .expect("linking to the app's server");
    assert_eq!(linked["environmentId"], status.environment_id);
    let listed = other_client
        .call("peerLinks.list", serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(listed["links"][0]["environmentId"], status.environment_id);
    assert_eq!(listed["links"][0]["status"], "reachable");

    other.shutdown().await;
    launched.shutdown().await;
}

#[tokio::test]
async fn local_only_does_not_answer_on_the_network_address() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        options(home.path(), Exposure::LocalOnly),
    )
    .await
    .unwrap();
    let host = launched.host.clone().unwrap();
    let port = host.status().port;
    assert!(
        host.status().endpoints.len() == 1,
        "only the loopback address is offered"
    );
    let lan = kiln_app::network::interfaces()
        .into_iter()
        .find(|i| !i.loopback && i.ip.is_ipv4());
    if let Some(lan) = lan {
        let attempt = reqwest::Client::new()
            .get(format!(
                "http://{}:{port}/.well-known/t3/environment",
                lan.ip
            ))
            .timeout(Duration::from_secs(3))
            .send()
            .await;
        assert!(attempt.is_err(), "answered on {}", lan.ip);
    }
    launched.shutdown().await;
}

#[tokio::test]
async fn switching_network_access_moves_the_listener_without_a_restart_and_remembers_it() {
    let home = tempfile::tempdir().unwrap();
    let host = ServerControl::start(HostOptions {
        home: home.path().to_path_buf(),
        port: 0,
        exposure: None,
        session_env: None,
        tailnet_launcher: None,
    })
    .await
    .unwrap();
    let before = host.status();
    assert_eq!(before.exposure, Exposure::LocalOnly, "off until asked for");
    assert_eq!(before.hosting, Hosting::Embedded);
    // A connection open across the switch: a restart would close it.
    let mut kept = tokio::net::TcpStream::connect(("127.0.0.1", before.port))
        .await
        .unwrap();
    assert!(keep_alive_get(&mut kept).await.starts_with("HTTP/1.1 200"));

    host.set_remote_access(true).await.unwrap();
    let after = host.status();
    assert_eq!(after.exposure, Exposure::NetworkAccessible);
    assert_eq!(after.port, before.port);
    assert!(!after.switching);
    assert!(keep_alive_get(&mut kept).await.starts_with("HTTP/1.1 200"));
    let lan = kiln_app::network::interfaces()
        .into_iter()
        .find(|i| !i.loopback && i.ip.is_ipv4());
    if let Some(lan) = lan {
        let answer = reqwest::Client::new()
            .get(format!(
                "http://{}:{}/.well-known/t3/environment",
                lan.ip, after.port
            ))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
    }
    let saved = std::fs::read_to_string(home.path().join(DESKTOP_SETTINGS_FILE)).unwrap();
    assert!(saved.contains("network-accessible"), "{saved}");
    // Still answers.
    let answer = reqwest::get(format!(
        "http://127.0.0.1:{}/.well-known/t3/environment",
        after.port
    ))
    .await
    .unwrap();
    assert_eq!(answer.status(), 200);

    host.set_remote_access(false).await.unwrap();
    assert_eq!(host.status().exposure, Exposure::LocalOnly);
    assert!(keep_alive_get(&mut kept).await.starts_with("HTTP/1.1 200"));
    host.set_remote_access(true).await.unwrap();
    host.shutdown().await;

    // The next run starts as the last one was left.
    let again = ServerControl::start(HostOptions {
        home: home.path().to_path_buf(),
        port: 0,
        exposure: None,
        session_env: None,
        tailnet_launcher: None,
    })
    .await
    .unwrap();
    assert_eq!(again.status().exposure, Exposure::NetworkAccessible);
    again.shutdown().await;
}

#[tokio::test]
async fn a_kiln_server_already_on_the_port_is_used_not_fought() {
    let home = tempfile::tempdir().unwrap();
    // The `kiln-server serve` of the user: same home, listening on a port.
    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    let app = App::open(server_options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let port = server.local_addr().port();

    let mut launch_options = LaunchOptions::new(home.path().to_path_buf());
    launch_options.port = port;
    let launched = launch(tokio::runtime::Handle::current(), launch_options)
        .await
        .unwrap();
    let host = launched.host.clone().unwrap();
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Attached);
    assert!(host.embedded_rpc().await.is_none());
    assert_eq!(status.port, port);
    assert!(status.notice.unwrap().contains("already running"));
    assert!(
        host.set_remote_access(true)
            .await
            .unwrap_err()
            .contains("kiln-server")
    );

    // The app still shows it as "Local", paired through the shared home.
    let rx = launched.backend.subscribe();
    next(&rx, "the attached server as Local", |update| match update {
        Update::EnvironmentUpserted(env)
            if env.label == "Local"
                && env.connection == kiln_app::model::ConnectionState::Connected =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    // Shutting the app down leaves the other process's server running.
    launched.shutdown().await;
    assert_eq!(
        reqwest::get(format!(
            "http://127.0.0.1:{port}/.well-known/t3/environment"
        ))
        .await
        .unwrap()
        .status(),
        200
    );
    server.shutdown().await;
}

fn host_options(home: &std::path::Path) -> HostOptions {
    HostOptions {
        home: home.to_path_buf(),
        port: 0,
        exposure: None,
        session_env: None,
        tailnet_launcher: None,
    }
}

#[tokio::test]
async fn a_server_of_this_home_is_found_on_whatever_port_it_is() {
    let home = tempfile::tempdir().unwrap();
    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    let app = App::open(server_options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    // The app's usual port, held by something else.
    let squatter = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut options = host_options(home.path());
    options.port = squatter.local_addr().unwrap().port();
    let host = within("the start", ServerControl::start(options))
        .await
        .unwrap();
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Attached, "{:?}", status.notice);
    assert_eq!(status.port, server.local_addr().port());
    let notice = status.notice.unwrap();
    assert!(notice.contains("already running"), "{notice}");
    host.shutdown().await;
    server.shutdown().await;
}

/// It listens on another address only, say. The app must not start a second server.
#[tokio::test]
async fn a_server_of_this_home_that_does_not_answer_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let lock = kiln_server::home_lock::HomeLock::acquire(home.path()).unwrap();
    // Bound but not listening for connections: refused, and nobody else gets the port.
    let bound = tokio::net::TcpSocket::new_v4().unwrap();
    bound.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = bound.local_addr().unwrap().port();
    lock.listening_on(port).unwrap();

    let host = within("the start", ServerControl::start(host_options(home.path())))
        .await
        .unwrap();
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Stopped);
    let notice = status.notice.unwrap();
    let pid = std::process::id();
    assert!(
        notice.contains(&format!("process ID {pid} on port {port}")),
        "{notice}"
    );
}

#[tokio::test]
async fn two_apps_started_at_the_same_moment_share_one_server() {
    let home = tempfile::tempdir().unwrap();
    let start = || ServerControl::start(host_options(home.path()));
    let (one, two) = within("both starts", async { tokio::join!(start(), start()) }).await;
    let (one, two) = (one.unwrap(), two.unwrap());
    let (a, b) = (one.status(), two.status());
    assert_eq!(a.port, b.port, "{a:?} {b:?}");
    let mut hosting = [a.hosting, b.hosting];
    hosting.sort_by_key(|hosting| *hosting != Hosting::Embedded);
    assert_eq!(hosting, [Hosting::Embedded, Hosting::Attached]);
    tokio::join!(one.shutdown(), two.shutdown());
}

#[tokio::test]
async fn a_port_held_by_something_else_falls_back_to_a_free_port_and_says_so() {
    let squatter = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taken = squatter.local_addr().unwrap().port();
    let home = tempfile::tempdir().unwrap();
    let host = ServerControl::start(HostOptions {
        home: home.path().to_path_buf(),
        port: taken,
        exposure: None,
        session_env: None,
        tailnet_launcher: None,
    })
    .await
    .unwrap();
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Embedded);
    assert_ne!(status.port, taken);
    let notice = status.notice.expect("a reason");
    assert!(notice.contains(&taken.to_string()), "{notice}");
    host.shutdown().await;
}

#[tokio::test]
async fn the_app_keeps_its_session_between_runs_so_devices_do_not_pile_up() {
    let home = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let launched = launch(
            tokio::runtime::Handle::current(),
            options(home.path(), Exposure::LocalOnly),
        )
        .await
        .unwrap();
        let rx = launched.backend.subscribe();
        network_where(&rx, "the local device", |n| {
            n.devices.iter().any(|d| d.current)
        })
        .await;
        launched.shutdown().await;
    }
    let launched = launch(
        tokio::runtime::Handle::current(),
        options(home.path(), Exposure::LocalOnly),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    let network = network_where(&rx, "the local device", |n| {
        n.devices.iter().any(|d| d.current)
    })
    .await;
    assert_eq!(network.devices.len(), 1, "{:#?}", network.devices);
    launched.shutdown().await;
}

#[tokio::test]
async fn the_app_reconnects_over_websocket_after_its_embedded_server_stops() {
    use kiln_app::model::ConnectionState::Connected;

    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        options(home.path(), Exposure::LocalOnly),
    )
    .await
    .unwrap();
    let host = launched.host.as_ref().unwrap();
    let rx = launched.backend.subscribe();
    let local_connection = |update: &Update| match update {
        Update::EnvironmentUpserted(env) if env.label == "Local" => {
            Some(env.connection == Connected)
        }
        _ => None,
    };
    next(&rx, "the embedded connection", |update| {
        local_connection(update).filter(|connected| *connected)
    })
    .await;

    host.shutdown().await;
    next(&rx, "the embedded connection to close", |update| {
        local_connection(update).filter(|connected| !connected)
    })
    .await;

    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = host.status().port;
    let app = App::open(server_options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    next(
        &rx,
        "the WebSocket connection to the replacement server",
        |update| local_connection(update).filter(|connected| *connected),
    )
    .await;

    launched.shutdown().await;
    server.shutdown().await;
}

trait IntoModel {
    fn into_model(self) -> kiln_app::model::network::Hosting;
}

impl IntoModel for Hosting {
    fn into_model(self) -> kiln_app::model::network::Hosting {
        match self {
            Hosting::Embedded => kiln_app::model::network::Hosting::Embedded,
            Hosting::Attached => kiln_app::model::network::Hosting::Attached,
            Hosting::Stopped => kiln_app::model::network::Hosting::Stopped,
        }
    }
}

/// Built-in Tailscale (TSN1): a switch of its own beside network access. It puts the server on the
/// tailnet as its own device without a restart, lists the device's `https://…ts.net` address
/// first (pairing links default to it), and is remembered under a Kiln-only key.
#[tokio::test]
async fn built_in_tailscale_switches_without_a_restart_and_is_remembered() {
    use kiln_tailnet::Status;
    use kiln_tailnet::fake::FakeLauncher;

    let home = tempfile::tempdir().unwrap();
    let launcher = FakeLauncher::new(Status::NeedsLogin {
        url: Some("https://login.tailscale.com/a/abc".into()),
    });
    let start = |launcher: Arc<FakeLauncher>| {
        ServerControl::start(HostOptions {
            home: home.path().to_path_buf(),
            port: 0,
            exposure: None,
            session_env: None,
            tailnet_launcher: Some(launcher),
        })
    };
    let host = start(launcher.clone()).await.unwrap();
    assert!(!host.status().tailscale.enabled, "off until asked for");
    let default = kiln_server::tailnet::default_hostname();
    assert_eq!(host.status().tailscale.hostname, default);
    let mut kept = tokio::net::TcpStream::connect(("127.0.0.1", host.status().port))
        .await
        .unwrap();

    host.set_tailscale(true).await.unwrap();
    let mut changes = host.watch();
    let signing_in = within(
        "the sign-in link",
        changes.wait_for(|s| matches!(s.tailscale.status, Some(Status::NeedsLogin { .. }))),
    )
    .await
    .unwrap()
    .clone();
    assert!(signing_in.tailscale.enabled);
    launcher
        .last()
        .unwrap()
        .set_status(FakeLauncher::running("kiln.tail1234.ts.net"));
    let serving = within(
        "the tailnet address",
        changes.wait_for(|s| matches!(s.tailscale.status, Some(Status::Running { .. }))),
    )
    .await
    .unwrap()
    .clone();
    let first = &serving.endpoints[0];
    assert_eq!(first.url, "https://kiln.tail1234.ts.net");
    assert_eq!(first.kind, kiln_app::network::EndpointKind::Tailscale);
    assert!(keep_alive_get(&mut kept).await.starts_with("HTTP/1.1 200"));

    // Network access is a separate switch, and saving one keeps the other.
    host.set_remote_access(true).await.unwrap();
    host.set_remote_access(false).await.unwrap();
    let saved = std::fs::read_to_string(home.path().join(DESKTOP_SETTINGS_FILE)).unwrap();
    assert!(
        saved.contains(r#""serverExposureMode": "local-only""#),
        "{saved}"
    );
    assert!(saved.contains("kilnBuiltInTailscale"), "{saved}");

    host.set_tailscale(false).await.unwrap();
    let off = host.status();
    assert!(!off.tailscale.enabled);
    assert_eq!(off.tailscale.status, None);
    assert!(off.endpoints.iter().all(|e| !e.url.starts_with("https://")));
    assert!(keep_alive_get(&mut kept).await.starts_with("HTTP/1.1 200"));

    host.set_tailscale(true).await.unwrap();
    host.shutdown().await;
    // The next run puts the device back on the tailnet.
    let again_launcher = FakeLauncher::new(FakeLauncher::running("kiln.tail1234.ts.net"));
    let again = start(again_launcher.clone()).await.unwrap();
    assert!(again.status().tailscale.enabled);
    assert_eq!(again_launcher.configs().len(), 1);
    assert_eq!(again_launcher.configs()[0].hostname, default);
    again.shutdown().await;
}

/// A `kiln-server serve --tailscale` the app attaches to: its device's state comes from the
/// server's runtime file, so its `ts.net` address is listed (first) for pairing, but the switch is
/// that server's to set.
#[tokio::test]
async fn an_attached_kiln_server_shows_its_tailnet_device_read_only() {
    use kiln_tailnet::fake::FakeLauncher;
    let home = tempfile::tempdir().unwrap();
    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    server_options.tailnet_launcher =
        FakeLauncher::new(FakeLauncher::running("kiln.tail1234.ts.net"));
    server_options.tailscale = Some(kiln_server::TailscaleOptions::default());
    let app = App::open(server_options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let port = server.local_addr().port();
    let mut serving = server.tailnet_status();
    within(
        "the device serving",
        serving.wait_for(|s| matches!(s, Some(kiln_tailnet::Status::Running { .. }))),
    )
    .await
    .unwrap();

    let host = ServerControl::start(HostOptions {
        home: home.path().to_path_buf(),
        port,
        exposure: None,
        session_env: None,
        tailnet_launcher: None,
    })
    .await
    .unwrap();
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Attached);
    assert_eq!(
        status.tailscale.status,
        Some(FakeLauncher::running("kiln.tail1234.ts.net"))
    );
    assert_eq!(status.endpoints[0].url, "https://kiln.tail1234.ts.net");
    assert!(
        host.set_tailscale(false)
            .await
            .unwrap_err()
            .contains("kiln-server")
    );
    host.shutdown().await;
    server.shutdown().await;
}

/// The device is `kiln-<this machine>` unless renamed in Settings; renaming a device that is on
/// puts it back on the tailnet under the new name, and clearing the name goes back to the default.
#[tokio::test]
async fn the_tailnet_device_is_named_after_the_machine_and_can_be_renamed() {
    use kiln_tailnet::fake::FakeLauncher;
    let home = tempfile::tempdir().unwrap();
    let launcher = FakeLauncher::new(FakeLauncher::running("x.tail1234.ts.net"));
    let host = ServerControl::start(HostOptions {
        home: home.path().to_path_buf(),
        port: 0,
        exposure: None,
        session_env: None,
        tailnet_launcher: Some(launcher.clone()),
    })
    .await
    .unwrap();
    let default = kiln_tailnet::default_device_name(&kiln_server::environment::default_label());
    assert!(default.starts_with("kiln-"), "{default}");
    assert_eq!(host.status().tailscale.hostname, default);

    // Renaming while off only saves the name.
    host.set_tailscale_hostname(Some("Work Mac".into()))
        .await
        .unwrap();
    assert_eq!(host.status().tailscale.hostname, "work-mac");
    assert!(launcher.configs().is_empty());

    host.set_tailscale(true).await.unwrap();
    assert_eq!(launcher.configs()[0].hostname, "work-mac");
    host.set_tailscale_hostname(Some("studio".into()))
        .await
        .unwrap();
    assert_eq!(launcher.configs()[1].hostname, "studio");
    assert!(host.status().tailscale.enabled);
    let saved = std::fs::read_to_string(home.path().join(DESKTOP_SETTINGS_FILE)).unwrap();
    assert!(saved.contains(r#""hostname": "studio""#), "{saved}");

    assert!(
        host.set_tailscale_hostname(Some(" ✓ ".into()))
            .await
            .is_err()
    );
    host.set_tailscale_hostname(None).await.unwrap();
    assert_eq!(host.status().tailscale.hostname, default);
    assert_eq!(launcher.configs()[2].hostname, default);
    let saved = std::fs::read_to_string(home.path().join(DESKTOP_SETTINGS_FILE)).unwrap();
    assert!(
        !saved.contains("hostname"),
        "the default is not pinned: {saved}"
    );
    host.shutdown().await;
}
