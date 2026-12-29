//! How the app finds, starts, switches and leaves its server, a process of its own.

#[path = "support/separate.rs"]
mod separate;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kiln_app::backend::Backend as _;
use kiln_app::host::{HostOptions, HostStatus, Hosting, ServerControl};
use kiln_app::launch::{LaunchOptions, launch};
use kiln_app::model::{Command, Update};
use kiln_app::network::{DESKTOP_SETTINGS_FILE, DesktopSettings, EndpointKind, Exposure};
use kiln_server::control::{self, Request};
use kiln_server::{App, RunningServer, ServerOptions, detached, home_lock};
use kiln_tailnet::Status;
use kiln_tailnet::fake::FakeLauncher;
use separate::{StopsServer, status_where, within, without_providers};

/// No provider: this is about the server alone.
fn options(home: &Path, stop_on_quit: bool) -> HostOptions {
    without_providers(home);
    HostOptions {
        home: home.to_path_buf(),
        port: 0,
        exposure: None,
        separate: separate::server(stop_on_quit),
    }
}

async fn start(options: HostOptions) -> Arc<ServerControl> {
    within("the start", ServerControl::start(options))
        .await
        .unwrap()
}

fn runs(status: &HostStatus) {
    assert_eq!(status.hosting, Hosting::Attached, "{:?}", status.notice);
    assert!(status.started_by_app);
    assert_eq!(status.notice, None);
}

fn holder(home: &Path) -> Option<u32> {
    let in_use = home_lock::in_use(home).unwrap()?;
    in_use.holder.map(|holder| holder.pid)
}

#[tokio::test]
async fn quitting_leaves_the_server_running_and_the_next_start_uses_it() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let first = start(options(home.path(), false)).await;
    runs(&first.status());
    let server = holder(home.path()).unwrap();
    assert_ne!(server, std::process::id());

    first.shutdown().await;
    drop(first);

    let second = start(options(home.path(), true)).await;
    runs(&second.status());
    assert_eq!(holder(home.path()), Some(server));

    // It is to stop the server it started, and it started none.
    second.shutdown().await;
    drop(second);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(holder(home.path()), Some(server));
}

#[tokio::test]
async fn an_app_that_is_to_stop_its_server_leaves_none_behind() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let host = start(options(home.path(), true)).await;
    runs(&host.status());

    within("the stop", host.shutdown()).await;

    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
}

#[tokio::test]
async fn the_users_own_server_is_used_and_never_stopped() {
    let home = tempfile::tempdir().unwrap();
    let options = options(home.path(), true);
    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    let app = App::open(server_options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();

    let host = start(options).await;
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Attached, "{:?}", status.notice);
    assert!(!status.started_by_app);
    assert_eq!(status.port, server.local_addr().port());
    host.shutdown().await;

    let mut asked = server.stop_requests();
    let asked = tokio::time::timeout(Duration::from_millis(300), asked.requested()).await;
    assert!(asked.is_err(), "the app stopped it");
    server.shutdown().await;
}

#[tokio::test]
async fn two_apps_started_at_the_same_moment_share_one_server() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (one, two) = tokio::join!(
        start(options(home.path(), false)),
        start(options(home.path(), false))
    );
    let (a, b) = (one.status(), two.status());
    runs(&a);
    runs(&b);
    assert_eq!(a.port, b.port);
}

/// A port that is taken is no reason to fail.
#[tokio::test]
async fn a_usual_port_that_is_taken_gives_way_to_a_free_one() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut options = options(home.path(), false);
    options.port = taken.local_addr().unwrap().port();
    let usual = options.port;
    // Accepts, so that the app sees something there at once.
    tokio::spawn(async move { while taken.accept().await.is_ok() {} });

    let status = start(options).await.status();

    assert_eq!(status.hosting, Hosting::Attached, "{:?}", status.notice);
    assert_ne!(status.port, usual);
    let notice = status.notice.unwrap();
    assert!(
        notice.contains(&format!("Port {usual} is used")),
        "{notice}"
    );
}

#[tokio::test]
async fn a_server_that_cannot_start_is_reported_with_its_reason_and_its_log() {
    let home = tempfile::tempdir().unwrap();
    let options = options(home.path(), false);
    // The database can't be opened.
    std::fs::create_dir(home.path().join("state.sqlite")).unwrap();

    let host = start(options).await;

    let status = host.status();
    assert_eq!(status.hosting, Hosting::Stopped);
    let notice = status.notice.unwrap();
    assert!(
        notice.contains("opening the orchestration store"),
        "{notice}"
    );
    let log = detached::log_file(home.path());
    assert!(notice.contains(&log.display().to_string()), "{notice}");
    let logged = std::fs::read_to_string(log).unwrap();
    assert!(
        logged.contains("opening the orchestration store"),
        "{logged}"
    );
}

#[tokio::test]
async fn a_missing_server_program_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let mut options = options(home.path(), false);
    options.separate.program = "/nowhere/kiln-server".into();

    let status = start(options).await.status();

    assert_eq!(status.hosting, Hosting::Stopped);
    let notice = status.notice.unwrap();
    assert!(notice.contains("/nowhere/kiln-server"), "{notice}");
}

#[tokio::test]
async fn without_a_server_of_its_own_the_app_starts_none() {
    let home = tempfile::tempdir().unwrap();
    let mut options = LaunchOptions::new(home.path().to_path_buf(), None);
    options.port = 0;

    let app = within(
        "the launch",
        launch(tokio::runtime::Handle::current(), options),
    )
    .await
    .unwrap();

    assert!(app.host.is_none());
    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
    assert!(!detached::log_file(home.path()).exists());
    app.shutdown().await;
}

async fn stopped(home: &Path) {
    control::request(home, &Request::Stop { pid: None })
        .await
        .unwrap();
    within("the server to stop", async {
        while home_lock::in_use(home).unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn network_access_is_switched_on_a_separate_server_and_survives_its_restart() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    // As an app from before this could be switched left it.
    std::fs::write(
        home.path().join(DESKTOP_SETTINGS_FILE),
        r#"{"serverExposureMode": "network-accessible"}"#,
    )
    .unwrap();
    let host = start(options(home.path(), false)).await;
    runs(&host.status());
    assert_eq!(host.status().exposure, Exposure::NetworkAccessible);
    let server = holder(home.path());

    host.set_remote_access(false).await.unwrap();
    let status = host.status();
    assert_eq!(status.exposure, Exposure::LocalOnly);
    assert!(!status.switching);
    assert_eq!(status.endpoints.len(), 1);
    assert_eq!(holder(home.path()), server, "the same process");
    stopped(home.path()).await;
    drop(host);
    let host = start(options(home.path(), false)).await;
    assert_eq!(host.status().exposure, Exposure::LocalOnly);

    host.set_remote_access(true).await.unwrap();
    stopped(home.path()).await;
    drop(host);
    let host = start(options(home.path(), false)).await;
    assert_eq!(host.status().exposure, Exposure::NetworkAccessible);
}

/// `--remote-access` and `--local-only`.
#[tokio::test]
async fn a_flag_applies_to_the_running_server_until_that_stops_and_is_not_saved() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let first = start(options(home.path(), false)).await;
    let server = holder(home.path());
    let mut with_flag = options(home.path(), false);
    with_flag.exposure = Some(Exposure::NetworkAccessible);

    let second = start(with_flag).await;

    runs(&second.status());
    assert_eq!(second.status().exposure, Exposure::NetworkAccessible);
    assert_eq!(holder(home.path()), server);
    // The other app sees it too.
    status_where(&first, "the change", |s| s.exposure.is_remote()).await;
    let saved = DesktopSettings::load(home.path());
    assert_eq!(saved.server_exposure_mode, Exposure::LocalOnly);

    // The next app start changes nothing; the next server start goes back to what is saved.
    let third = start(options(home.path(), false)).await;
    assert_eq!(third.status().exposure, Exposure::NetworkAccessible);
    stopped(home.path()).await;
    drop((first, second, third));
    let fourth = start(options(home.path(), false)).await;
    assert_eq!(fourth.status().exposure, Exposure::LocalOnly);
}

/// Stands in for a server process, with a tailnet that the test controls.
async fn serve(home: &Path, started_by_app: bool, launcher: Arc<FakeLauncher>) -> RunningServer {
    let mut server_options = ServerOptions::new(home.to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    server_options.started_by_app = started_by_app;
    server_options.tailnet_launcher = launcher;
    let app = App::open(server_options).unwrap();
    let registry = app.default_registry();
    app.serve(registry).await.unwrap()
}

#[tokio::test]
async fn tailscale_is_switched_on_a_separate_server_and_its_progress_shows() {
    let home = tempfile::tempdir().unwrap();
    let options = options(home.path(), false);
    let signing_in = Status::NeedsLogin {
        url: Some("https://login.tailscale.com/a/abc".into()),
    };
    let launcher = FakeLauncher::new(signing_in.clone());
    let server = serve(home.path(), true, launcher.clone()).await;
    let host = start(options).await;
    runs(&host.status());
    let before = host.status().tailscale;
    assert!(before.available && !before.enabled);

    host.set_tailscale(true).await.unwrap();
    assert!(host.status().tailscale.enabled);
    status_where(&host, "the sign-in link", |s| {
        s.tailscale.status == Some(signing_in.clone())
    })
    .await;
    let running = FakeLauncher::running("kiln.tail1234.ts.net");
    launcher.last().unwrap().set_status(running.clone());
    let serving = status_where(&host, "the address", |s| {
        s.tailscale.status == Some(running.clone())
    })
    .await;
    assert_eq!(serving.endpoints[0].kind, EndpointKind::Tailscale);
    // Looking at the interfaces again keeps it.
    host.refresh_addresses().await;
    assert_eq!(host.status().tailscale, serving.tailscale);

    host.set_tailscale_hostname(Some("Studio".into()))
        .await
        .unwrap();
    assert_eq!(host.status().tailscale.hostname, "studio");
    let refused = host.set_tailscale_hostname(Some(" ✓ ".into())).await;
    assert!(refused.unwrap_err().contains("not a device name"));
    host.set_tailscale(false).await.unwrap();
    assert_eq!(host.status().tailscale.status, None);
    let saved = DesktopSettings::load(home.path()).tailscale();
    assert_eq!(
        (saved.enabled, saved.hostname.as_deref()),
        (false, Some("studio"))
    );
    server.shutdown().await;
}

/// One request on a connection that stays open.
async fn answers(stream: &mut tokio::net::TcpStream) -> bool {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let request = b"GET /.well-known/t3/environment HTTP/1.1\r\nHost: localhost\r\n\r\n";
    stream.write_all(request).await.unwrap();
    let mut buffer = vec![0; 64 * 1024];
    let read = within("a response", stream.read(&mut buffer))
        .await
        .unwrap();
    buffer[..read].starts_with(b"HTTP/1.1 200")
}

/// Built-in Tailscale (TSN1): a switch of its own beside network access. It puts the server on the
/// tailnet as its own device without a restart, lists the device's `https://…ts.net` address
/// first (pairing links default to it), and is remembered under a Kiln-only key.
#[tokio::test]
async fn built_in_tailscale_switches_without_a_restart_and_is_remembered() {
    let home = tempfile::tempdir().unwrap();
    let launcher = FakeLauncher::new(Status::NeedsLogin {
        url: Some("https://login.tailscale.com/a/abc".into()),
    });
    let options = options(home.path(), true);
    let server = serve(home.path(), true, launcher.clone()).await;
    let host = start(options.clone()).await;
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
    assert_eq!(first.kind, EndpointKind::Tailscale);
    assert!(answers(&mut kept).await);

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
    assert!(answers(&mut kept).await);

    host.set_tailscale(true).await.unwrap();
    host.shutdown().await;
    server.shutdown().await;
    // The next run puts the device back on the tailnet.
    if kiln_tailnet::AVAILABLE {
        eprintln!("not started again: this kiln-server would ask Tailscale for a device");
        return;
    }
    let again = start(options).await;
    runs(&again.status());
    let tailscale = again.status().tailscale;
    assert!(tailscale.enabled);
    assert_eq!(tailscale.hostname, default);
    again.shutdown().await;
}

/// The device is `kiln-<this machine>` unless renamed in Settings; renaming a device that is on
/// puts it back on the tailnet under the new name, and clearing the name goes back to the default.
#[tokio::test]
async fn the_tailnet_device_is_named_after_the_machine_and_can_be_renamed() {
    let home = tempfile::tempdir().unwrap();
    let launcher = FakeLauncher::new(FakeLauncher::running("x.tail1234.ts.net"));
    let options = options(home.path(), false);
    let server = serve(home.path(), true, launcher.clone()).await;
    let host = start(options).await;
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
    server.shutdown().await;
}

#[tokio::test]
async fn a_flag_is_ignored_with_a_notice_for_the_users_own_server() {
    for (exposure, flag) in [
        (Exposure::NetworkAccessible, "--remote-access"),
        (Exposure::LocalOnly, "--local-only"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let mut options = options(home.path(), false);
        options.exposure = Some(exposure);
        let launcher = FakeLauncher::new(Status::Starting);
        let server = serve(home.path(), false, launcher).await;

        let status = start(options).await.status();

        assert!(!status.controllable());
        assert_eq!(status.exposure, Exposure::LocalOnly);
        let notice = status.notice.unwrap();
        assert!(
            notice.contains(&format!("`{flag}` was ignored")),
            "{notice}"
        );
        server.shutdown().await;
    }
}

#[tokio::test]
async fn the_app_stops_a_server_that_an_earlier_app_started() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(start(options(home.path(), false)).await);
    let host = start(options(home.path(), false)).await;
    runs(&host.status());

    within("the stop", host.stop_server()).await.unwrap();

    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Stopped);
    assert_eq!(status.notice, None);
    // One that has stopped already is what was asked for.
    within("stopping again", host.stop_server()).await.unwrap();
}

/// Also when it took the place of the app's own since.
#[tokio::test]
async fn the_app_does_not_stop_a_server_the_user_started() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let host = start(options(home.path(), false)).await;
    within("the stop", host.stop_server()).await.unwrap();
    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    let app = App::open(server_options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();

    let refused = within("the refusal", host.stop_server()).await.unwrap_err();

    assert!(refused.contains("was not started by the app"), "{refused}");
    let mut asked = server.stop_requests();
    let asked = tokio::time::timeout(Duration::from_millis(300), asked.requested()).await;
    assert!(asked.is_err(), "the app stopped it");
    server.shutdown().await;
}

#[tokio::test]
async fn a_server_that_does_not_stop_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let host = start(options(home.path(), false)).await;
    let server = holder(home.path()).unwrap() as i32;
    // SAFETY: plain syscall, on the process this test started.
    unsafe { libc::kill(server, libc::SIGSTOP) };

    let stopped = within("the wait", host.stop_server_within(Duration::from_secs(1))).await;

    // SAFETY: as above.
    unsafe { libc::kill(server, libc::SIGCONT) };
    let error = stopped.unwrap_err();
    assert!(error.contains("did not stop within 1 second"), "{error}");
    assert_eq!(host.status().hosting, Hosting::Attached);
}

/// What the window's Quit and Stop Server asks for, and waits for.
#[tokio::test]
async fn the_window_hears_what_runs_and_once_the_server_has_stopped() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    // For its settings: no provider.
    options(home.path(), false);
    let server = Some(separate::server(false));
    let mut options = LaunchOptions::new(home.path().to_path_buf(), server);
    options.port = 0;
    let launching = launch(tokio::runtime::Handle::current(), options);
    let app = within("the launch", launching).await.unwrap();
    let updates = app.backend.subscribe();
    let work = async || {
        app.backend.execute(Command::AskServerWork);
        within("what runs", async {
            loop {
                if let Update::ServerWork(work) = updates.recv().await.unwrap() {
                    return work;
                }
            }
        })
        .await
    };
    assert_eq!(work().await, Some(Default::default()));
    let server = holder(home.path()).unwrap() as i32;
    // SAFETY: plain syscalls, on the process this test started.
    unsafe { libc::kill(server, libc::SIGSTOP) };
    let unknown = work().await;
    unsafe { libc::kill(server, libc::SIGCONT) };
    assert_eq!(unknown, None);

    app.backend
        .execute(Command::StopServer { confirmed: false });

    let answer = within("the answer", async {
        loop {
            if let Update::ServerStopped(result) = updates.recv().await.unwrap() {
                return result;
            }
        }
    })
    .await;
    assert_eq!(answer, Ok(()));
    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
    app.shutdown().await;
}

#[tokio::test]
async fn a_stopped_server_is_no_longer_shown_and_the_next_one_is_followed() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let host = start(options(home.path(), false)).await;
    host.stop_server().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let status = host.status();
    assert_eq!(status.hosting, Hosting::Stopped);
    assert!(status.endpoints.is_empty(), "{:?}", status.endpoints);
    let refused = host.set_remote_access(true).await;
    assert!(refused.unwrap_err().contains("not running"));

    let other = start(options(home.path(), false)).await;
    let attached = |s: &HostStatus| s.hosting == Hosting::Attached;
    status_where(&host, "the other app's server", attached).await;
    other.set_remote_access(true).await.unwrap();
    status_where(&host, "its change", |s| s.exposure.is_remote()).await;
}

/// Also of a server that this app uses only later, whichever way it learns of that first.
#[tokio::test]
async fn what_the_next_server_says_of_tailscale_is_not_lost() {
    let home = tempfile::tempdir().unwrap();
    let options = options(home.path(), false);
    let launcher = || FakeLauncher::new(Status::Starting);
    let first = serve(home.path(), true, launcher()).await;
    let host = start(options).await;
    assert!(host.status().tailscale.available);
    first.shutdown().await;
    status_where(&host, "the end", |s| s.hosting == Hosting::Stopped).await;
    let next = serve(home.path(), true, launcher()).await;
    status_where(&host, "the next server", |s| {
        s.hosting == Hosting::Attached && s.tailscale.available
    })
    .await;
    next.shutdown().await;
}

/// From an AppImage the server is a copy in the home, which outlives the image.
#[tokio::test]
async fn an_appimages_server_is_switched_and_a_restart_keeps_what_it_saved() {
    use kiln_app::model::network::ServerAction;
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let image = tempfile::tempdir().unwrap();
    let program = image.path().join("kiln-server");
    std::fs::copy(separate::server(false).program, &program).unwrap();
    let mut from_image = options(home.path(), false);
    let separate = &mut from_image.separate;
    separate.program = program;
    let mut env: Vec<_> = std::env::vars_os().collect();
    env.push(("APPDIR".into(), image.path().into()));
    separate.env = Some(env);
    let runs_from_a_copy = || {
        let pid = holder(home.path()).unwrap().to_string();
        let ps = std::process::Command::new("ps")
            .args(["-ww", "-o", "args=", "-p", &pid])
            .output()
            .unwrap();
        let args = String::from_utf8(ps.stdout).unwrap();
        assert!(args.contains("/server-copies/kiln-server-"), "{args}");
    };
    // Unsaved, so the restart drops it.
    from_image.exposure = Some(Exposure::NetworkAccessible);
    let host = start(from_image).await;
    runs(&host.status());
    runs_from_a_copy();
    let port = host.status().port;
    assert!(host.status().exposure.is_remote());
    let name = |s: &HostStatus| s.tailscale.hostname.clone();
    host.set_tailscale_hostname(Some("Studio".into()))
        .await
        .unwrap();

    let restart = async |remote: bool| {
        let before = holder(home.path());
        within("the restart", host.perform(ServerAction::Restart))
            .await
            .unwrap();
        assert_ne!(holder(home.path()), before);
        runs_from_a_copy();
        let status = status_where(&host, "the saved settings", |s| {
            name(s) == "studio" && s.exposure.is_remote() == remote
        })
        .await;
        assert_eq!(status.port, port);
    };
    restart(false).await;
    host.set_remote_access(true).await.unwrap();
    restart(true).await;

    host.shutdown().await;
    drop(host);
    drop(image);
    // The next app, updated or not, still switches that server.
    let next = start(options(home.path(), false)).await;
    runs(&next.status());
    runs_from_a_copy();
    assert_eq!(name(&next.status()), "studio");
    next.set_remote_access(false).await.unwrap();
    assert_eq!(next.status().exposure, Exposure::LocalOnly);
    let saved = DesktopSettings::load(home.path());
    assert_eq!(saved.server_exposure_mode, Exposure::LocalOnly);
    assert_eq!(saved.tailscale().hostname.as_deref(), Some("studio"));
}

/// Stands in for the server inside an app from before the server was a process of its own, or for
/// a `kiln-server` of that time: it answers, and says where it is, but takes no lock.
struct OlderServer {
    port: u16,
    answers: tokio::task::JoinHandle<()>,
}

impl OlderServer {
    async fn of(home: &Path) -> OlderServer {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let id = kiln_server::environment::load_or_create_environment_id(home).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = serde_json::json!({
            "host": "127.0.0.1", "port": port, "pid": std::process::id(),
        });
        std::fs::write(home.join("server-runtime.json"), state.to_string()).unwrap();
        let answers = tokio::spawn(async move {
            let body = serde_json::json!({"environmentId": id}).to_string();
            let length = body.len();
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n\
                 Connection: close\r\n\r\n{body}"
            );
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        OlderServer { port, answers }
    }
}

/// The app was updated while the old one is still open. Two servers would write to one home.
#[tokio::test]
async fn the_server_inside_an_older_app_that_is_still_open_is_used_until_that_app_quits() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let older = OlderServer::of(home.path()).await;

    // It isn't on the usual port, so only `server-runtime.json` leads to it.
    let host = start(options(home.path(), false)).await;

    let status = host.status();
    assert_eq!(status.hosting, Hosting::Attached, "{:?}", status.notice);
    assert_eq!(status.port, older.port);
    assert!(!status.controllable());
    let notice = status.notice.unwrap();
    assert!(notice.contains("older version of Kiln"), "{notice}");
    // Longer than a few looks at whether the server is still there.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(host.status().hosting, Hosting::Attached);
    assert_eq!(holder(home.path()), None, "a second server");

    older.answers.abort();
    let ended = status_where(&host, "the end", |s| s.hosting == Hosting::Stopped).await;
    assert_eq!(ended.notice, None);
    let start = host.perform(kiln_app::model::network::ServerAction::Start);
    within("the start", start).await.unwrap();
    runs(&host.status());
}
