//! One server per home, as the app sees it: it uses the server that holds the home's lock, wherever
//! that listens, and starts its own only when there is none.

use std::time::Duration;

use kiln_app::host::{HostOptions, Hosting, ServerControl};
use kiln_server::{App, ServerOptions};

async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn host_options(home: &std::path::Path) -> HostOptions {
    HostOptions {
        home: home.to_path_buf(),
        port: 0,
        exposure: None,
        session_env: None,
        tailnet_launcher: None,
        separate: None,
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

/// A port that nothing listens on.
async fn unused_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// The app opened again right after it quit: its server has given up its port but is still ending
/// its providers.
#[tokio::test]
async fn the_app_waits_for_a_server_that_is_stopping_and_then_runs_its_own() {
    let home = tempfile::tempdir().unwrap();
    let lock = kiln_server::home_lock::HomeLock::acquire(home.path()).unwrap();
    lock.listening_on(unused_port().await).unwrap();
    lock.stopping().unwrap();
    // Longer than a server that says it listens may refuse connections.
    let stops = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        drop(lock);
    });
    let host = within("the start", ServerControl::start(host_options(home.path())))
        .await
        .unwrap();
    assert!(stops.is_finished());
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Embedded, "{:?}", status.notice);
    host.shutdown().await;
}

/// It listens on another address only, say. The app must not start a second server.
#[tokio::test]
async fn a_server_of_this_home_that_does_not_answer_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let lock = kiln_server::home_lock::HomeLock::acquire(home.path()).unwrap();
    let port = unused_port().await;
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

/// Until the app no longer runs a server itself, `kiln-server stop` reaches the one inside it.
#[tokio::test]
async fn the_apps_own_server_can_be_asked_to_stop() {
    use kiln_server::control::{Reply, Request, request};

    let home = tempfile::tempdir().unwrap();
    let host = within("the start", ServerControl::start(host_options(home.path())))
        .await
        .unwrap();
    assert_eq!(host.status().hosting, Hosting::Embedded);

    let reply = request(home.path(), &Request::Stop).await.unwrap();

    let pid = std::process::id();
    assert_eq!(reply, Reply::Stopping { pid });
    within("the app to hear of it", host.stop_requested()).await;
    within("the stop", host.shutdown()).await;
    assert_eq!(kiln_server::home_lock::in_use(home.path()).unwrap(), None);
}
