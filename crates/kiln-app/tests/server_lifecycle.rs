//! Restarting, stopping and starting the app's server, and noticing that it ended: as the Server
//! section of Settings has it. Every server here is a real `kiln-server` process.

#[path = "support/separate.rs"]
mod separate;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kiln_app::backend::Backend as _;
use kiln_app::host::{HostStatus, Hosting, ServerControl};
use kiln_app::launch::{Launch, LaunchOptions, launch};
use kiln_app::model::network::{Age, CutsOff, OtherBuild, ServerAction};
use kiln_app::model::{Command, ConnectionState, Update};
use kiln_app::network::Exposure;
use kiln_build::Build;
use kiln_client::connection::WsConnector;
use kiln_client::credentials::MemoryCredentialStore;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::supervisor::{self, BackoffPolicy};
use kiln_client::terminal::{LaunchOptions as Shell, TerminalRef};
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use kiln_server::{App, ServerOptions, detached, home_lock, runtime_state};
use separate::StopsServer;

async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// No provider: this is about the server alone. Its login shell is a plain `/bin/sh` with the
/// home's own profile.
fn options(home: &Path) -> LaunchOptions {
    let off = serde_json::json!({"enabled": false});
    let settings = serde_json::json!({"providers": {
        "claudeAgent": off, "codex": off, "antigravity": off, "vibe": off,
    }});
    std::fs::write(home.join("settings.json"), settings.to_string()).unwrap();
    let env = [
        ("HOME", home.as_os_str()),
        ("SHELL", "/bin/sh".as_ref()),
        ("PATH", "/usr/bin:/bin".as_ref()),
    ];
    let mut separate = separate::server(false);
    separate.env = Some(env.map(|(name, value)| (name.into(), value.into())).into());
    let mut options = LaunchOptions::new(home.to_path_buf(), Some(separate));
    options.port = 0;
    options
}

async fn open(home: &Path) -> (Launch, Arc<ServerControl>) {
    let opened = launch(tokio::runtime::Handle::current(), options(home));
    let app = within("the launch", opened).await.unwrap();
    let host = app.host.clone().unwrap();
    (app, host)
}

async fn status_where(
    host: &ServerControl,
    what: &str,
    accept: impl FnMut(&HostStatus) -> bool,
) -> HostStatus {
    let mut changes = host.watch();
    within(what, changes.wait_for(accept))
        .await
        .unwrap()
        .clone()
}

fn pid(status: &HostStatus) -> u32 {
    status.server.process.as_ref().expect("a server runs").pid
}

fn kill(status: &HostStatus) {
    // SAFETY: a plain syscall, on a server this test started.
    unsafe { libc::kill(pid(status) as i32, libc::SIGKILL) };
}

async fn local_is(updates: &async_channel::Receiver<Update>, connected: bool) {
    let wait = async {
        loop {
            if let Update::EnvironmentUpserted(environment) = updates.recv().await.unwrap()
                && environment.label == "Local"
                && (environment.connection == ConnectionState::Connected) == connected
            {
                return;
            }
        }
    };
    within("the app's connection", wait).await;
}

/// A paired phone, say.
async fn device(home: &Path, port: u16) -> Arc<EnvironmentRegistry> {
    let registry = Arc::new(EnvironmentRegistry::new(
        Arc::new(MemoryCredentialStore::default()),
        Arc::new(WsConnector::default()),
        BackoffPolicy::default(),
    ));
    let code = issue_pairing_credential(home, PairingOptions::default()).unwrap();
    let target =
        PairingTarget::from_host_and_code(&format!("127.0.0.1:{port}"), &code.credential).unwrap();
    registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    registry
}

async fn device_is_ready(registry: &EnvironmentRegistry, id: &str) {
    let client = registry.get(id).unwrap();
    let mut changes = client.connection_state().subscribe();
    let ready = async {
        while client.connection_state().get() != supervisor::ConnectionState::Ready {
            changes.changed().await;
        }
    };
    within("the device's connection", ready).await;
}

#[tokio::test]
async fn a_restart_keeps_the_port_the_connection_and_the_paired_devices() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let updates = app.backend.subscribe();
    local_is(&updates, true).await;
    let before = host.status();
    let device = device(home.path(), before.port).await;
    device_is_ready(&device, &before.environment_id).await;

    within("the restart", host.perform(ServerAction::Restart))
        .await
        .unwrap();

    let after = host.status();
    assert_eq!(after.hosting, Hosting::Attached);
    assert_eq!(after.port, before.port);
    assert_ne!(pid(&after), pid(&before));
    assert_eq!(after.server.action, None);
    assert_eq!(after.notice, None);
    local_is(&updates, false).await;
    local_is(&updates, true).await;
    device_is_ready(&device, &before.environment_id).await;
}

#[tokio::test]
async fn a_restart_reads_the_login_shells_path_again() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let profile = |path: &str| {
        std::fs::write(home.path().join(".profile"), format!("PATH={path}:$PATH\n")).unwrap();
    };
    let log = || std::fs::read_to_string(detached::log_file(home.path())).unwrap();
    profile("/before");
    let (_app, host) = open(home.path()).await;
    assert!(log().contains("PATH=/before:"), "{}", log());

    profile("/after");
    within("the restart", host.perform(ServerAction::Restart))
        .await
        .unwrap();

    assert!(log().contains("PATH=/after:"), "{}", log());
    assert!(!log().contains("/before"), "{}", log());
}

#[tokio::test]
async fn a_stopped_server_starts_again_from_the_app_and_with_the_next_launch() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let updates = app.backend.subscribe();
    let port = host.status().port;

    within("the stop", host.perform(ServerAction::Stop))
        .await
        .unwrap();
    let stopped = host.status();
    assert_eq!(stopped.hosting, Hosting::Stopped);
    assert_eq!((stopped.server.crashed, stopped.notice), (false, None));
    local_is(&updates, false).await;

    within("the start", host.perform(ServerAction::Start))
        .await
        .unwrap();
    assert_eq!(host.status().hosting, Hosting::Attached);
    assert_eq!(host.status().port, port);
    local_is(&updates, true).await;

    within("the stop", host.perform(ServerAction::Stop))
        .await
        .unwrap();
    drop((app, host));
    let (_app, host) = open(home.path()).await;
    assert_eq!(host.status().hosting, Hosting::Attached);
}

/// Quit and Stop Server while the server restarts, whoever asked for that.
#[tokio::test]
async fn a_server_that_is_stopped_during_a_restart_does_not_come_back() {
    for when_idle in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let _ends = StopsServer(home.path());
        let (_app, host) = open(home.path()).await;
        let restarting = tokio::spawn({
            let host = host.clone();
            async move {
                match when_idle {
                    true => host.restart_when_idle(true).await,
                    false => host.perform(ServerAction::Restart).await,
                }
            }
        });
        status_where(&host, "the old server's end", |s| {
            s.hosting == Hosting::Stopped && s.server.action == Some(ServerAction::Restart)
        })
        .await;

        within("the stop", host.stop_server()).await.unwrap();

        within("the restart", restarting).await.unwrap().unwrap();
        // Long enough for a start that was under way.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
        let status = host.status();
        assert_eq!(status.hosting, Hosting::Stopped);
        assert_eq!((status.server.action, status.notice), (None, None));
    }
}

/// `kiln-server stop`, then `kiln-server serve`, in a terminal.
#[tokio::test]
async fn a_stop_and_a_start_elsewhere_show_in_the_app() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let updates = app.backend.subscribe();

    kiln_server::stop::stop(home.path(), Duration::from_secs(30))
        .await
        .unwrap();
    let stopped = status_where(&host, "the stop", |s| s.hosting == Hosting::Stopped).await;
    assert_eq!((stopped.server.crashed, stopped.notice), (false, None));
    local_is(&updates, false).await;

    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    let server = App::open(server_options).unwrap();
    let registry = server.default_registry();
    let server = server.serve(registry).await.unwrap();
    let started = status_where(&host, "the start", |s| s.hosting == Hosting::Attached).await;
    assert_eq!(started.port, server.local_addr().port());
    assert!(!started.started_by_app);
    assert_eq!(age(&started), None);
    local_is(&updates, true).await;

    // It is the user's now.
    let refused = host.perform(ServerAction::Restart).await.unwrap_err();
    assert!(refused.contains("not started by the app"), "{refused}");
    assert_eq!(host.status().hosting, Hosting::Attached);
    assert_eq!(host.status().server.action, None);
    drop((app, host));
    server.shutdown().await;
}

#[tokio::test]
async fn a_killed_server_is_reported_as_crashed_and_can_be_restarted() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let before = host.status();

    kill(&before);

    let crashed = status_where(&host, "the crash", |s| s.hosting == Hosting::Stopped).await;
    assert!(crashed.server.crashed);
    let notice = crashed.notice.unwrap();
    assert!(notice.contains("crashed"), "{notice}");
    assert!(notice.contains("ended by signal 9 (SIGKILL)"), "{notice}");
    let log = crashed.server.log.unwrap();
    assert!(log.exists());

    let updates = app.backend.subscribe();
    within("the restart", host.perform(ServerAction::Start))
        .await
        .unwrap();
    let after = host.status();
    assert_eq!(after.port, before.port);
    assert!(!after.server.crashed);
    assert_eq!(after.notice, None);
    local_is(&updates, true).await;
}

/// The app is not its parent, so nobody tells it how the process ended.
#[tokio::test]
async fn a_killed_server_of_an_earlier_app_is_reported_as_crashed_too() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    let (_app, host) = open(home.path()).await;

    kill(&host.status());

    let crashed = status_where(&host, "the crash", |s| s.hosting == Hosting::Stopped).await;
    assert!(crashed.server.crashed);
    let notice = crashed.notice.unwrap();
    assert!(notice.contains("without shutting down"), "{notice}");
}

#[tokio::test]
async fn a_server_that_could_not_start_can_be_started_once_the_reason_is_gone() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let database = home.path().join("state.sqlite");
    std::fs::create_dir(&database).unwrap();
    let (app, host) = open(home.path()).await;
    let failed = host.status();
    assert_eq!(failed.hosting, Hosting::Stopped);
    assert!(!failed.server.crashed);
    assert!(failed.server.log.unwrap().exists());
    let error = within("the failure", host.perform(ServerAction::Start))
        .await
        .unwrap_err();
    assert!(error.contains("opening the orchestration store"), "{error}");

    std::fs::remove_dir(&database).unwrap();
    let updates = app.backend.subscribe();
    within("the start", host.perform(ServerAction::Start))
        .await
        .unwrap();

    local_is(&updates, true).await;
    assert!(home_lock::in_use(home.path()).unwrap().is_some());
}

/// The buttons of the Server section.
#[tokio::test]
async fn a_restart_asks_first_when_a_command_runs_and_not_when_nothing_does() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let restart = |confirmed| {
        app.backend.execute(Command::ControlServer {
            action: ServerAction::Restart,
            confirmed,
        });
    };
    let first = pid(&host.status());
    let replaced = |old: u32| {
        move |status: &HostStatus| {
            let process = status.server.process.as_ref();
            process.is_some_and(|process| process.pid != old) && status.server.action.is_none()
        }
    };

    restart(false);
    let idle = status_where(&host, "the restart", replaced(first)).await;

    let device = device(home.path(), idle.port).await;
    device_is_ready(&device, &idle.environment_id).await;
    let terminals = device
        .get(&idle.environment_id)
        .unwrap()
        .terminals()
        .unwrap();
    let terminal = TerminalRef::new("thread-1", "term-1");
    let shell = Shell::in_dir(home.path().display().to_string()).size(80, 24);
    terminals.open(&terminal, &shell).await.unwrap();
    terminals.write(&terminal, "sleep 60\n").await.unwrap();
    let runs = async {
        while host.work().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    within("the command", runs).await;

    let updates = app.backend.subscribe();
    restart(false);
    let asked = async {
        loop {
            if let Update::ConfirmServerAction { action, work } = updates.recv().await.unwrap() {
                return (action, work.unwrap());
            }
        }
    };
    let (action, work) = within("the question", asked).await;
    assert_eq!(action, ServerAction::Restart);
    assert_eq!(work.commands.len(), 1, "{work:?}");
    assert_eq!(pid(&host.status()), pid(&idle), "it waits for the answer");

    restart(true);
    status_where(&host, "the restart", replaced(pid(&idle))).await;
}

/// An app that is to stop its server on quitting leaves an earlier app's alone, until it has
/// replaced that with its own.
#[tokio::test]
async fn a_restarted_server_is_this_apps_own() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    let mut options = options(home.path());
    options.separate.as_mut().unwrap().stop_on_quit = true;
    let opened = launch(tokio::runtime::Handle::current(), options);
    let app = within("the launch", opened).await.unwrap();
    let host = app.host.clone().unwrap();
    assert!(!host.status().stops_on_quit);

    within("the restart", host.perform(ServerAction::Restart))
        .await
        .unwrap();
    assert!(host.status().stops_on_quit);

    within("the quit", app.shutdown()).await;
    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
}

#[test]
fn the_app_and_its_server_print_the_same_build() {
    let version = |program: &Path| {
        let output = std::process::Command::new(program)
            .arg("--version")
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let build = Build::this();
    let app = Path::new(env!("CARGO_BIN_EXE_kiln"));
    assert_eq!(version(app), format!("kiln {build}\n"));
    let server = separate::server(false).program;
    assert_eq!(version(&server), format!("kiln-server {build}\n"));
}

/// Has the running server say it is of `build`; `None`: as one from before builds were told apart.
fn pretend_the_server_is(home: &Path, build: Option<Build>) {
    let mut state = runtime_state::read(home).unwrap();
    state.build = build;
    runtime_state::write(home, &state).unwrap();
}

fn built(days_from_now: i64) -> Build {
    let mut build = Build::this().clone();
    build.built_at += chrono::Duration::days(days_from_now);
    build
}

fn age(status: &HostStatus) -> Option<Age> {
    status.server.other_build.as_ref().map(|other| other.age)
}

/// Runs `sleep 60` in a terminal of the server, as a paired device does.
struct Sleeping {
    device: Arc<EnvironmentRegistry>,
    id: String,
}

impl Sleeping {
    async fn start(home: &Path, host: &ServerControl) -> Sleeping {
        let status = host.status();
        let device = device(home, status.port).await;
        device_is_ready(&device, &status.environment_id).await;
        let sleeping = Sleeping {
            device,
            id: status.environment_id,
        };
        let client = sleeping.device.get(&sleeping.id).unwrap();
        let shell = Shell::in_dir(home.display().to_string()).size(80, 24);
        let terminals = client.terminals().unwrap();
        terminals.open(&Self::terminal(), &shell).await.unwrap();
        sleeping.write("sleep 60\n").await;
        let runs = async {
            while host.work().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        within("the command", runs).await;
        sleeping
    }

    fn terminal() -> TerminalRef {
        TerminalRef::new("thread-1", "term-1")
    }

    async fn write(&self, data: &str) {
        let client = self.device.get(&self.id).unwrap();
        let terminals = client.terminals().unwrap();
        terminals.write(&Self::terminal(), data).await.unwrap();
    }

    async fn end(&self) {
        self.write("\u{3}").await;
    }
}

fn replaced(old: u32) -> impl FnMut(&HostStatus) -> bool {
    move |status| {
        let process = status.server.process.as_ref();
        process.is_some_and(|process| process.pid != old) && status.server.action.is_none()
    }
}

#[tokio::test]
async fn an_idle_older_server_is_replaced_when_the_app_starts() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let mut old = host.status();
    assert_eq!(age(&old), None);
    assert!(!old.server.replaced_another);
    drop((app, host));

    for older in [Some(built(-1)), None] {
        pretend_the_server_is(home.path(), older);
        let (app, host) = open(home.path()).await;
        let new = host.status();
        assert_eq!(new.hosting, Hosting::Attached, "{:?}", new.notice);
        assert_ne!(pid(&new), pid(&old), "{:?}", new.server.not_replaced);
        assert_eq!(new.port, old.port);
        assert!(new.started_by_app);
        let process = new.server.process.as_ref().unwrap();
        assert_eq!(process.build.as_ref(), Some(Build::this()));
        assert_eq!(age(&new), None);
        assert!(new.server.replaced_another, "the user sees it");
        local_is(&app.backend.subscribe(), true).await;
        old = new;
    }

    // Nothing is left to replace, or to tell.
    let (_app, host) = open(home.path()).await;
    assert_eq!(pid(&host.status()), pid(&old));
    assert!(!host.status().server.replaced_another);
}

#[tokio::test]
async fn a_busy_older_server_is_left_alone_until_the_user_chooses() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let sleeping = Sleeping::start(home.path(), &host).await;
    let old = pid(&host.status());
    drop((app, host));
    pretend_the_server_is(home.path(), Some(built(-1)));

    let (app, host) = open(home.path()).await;
    let found = host.status();
    assert_eq!(pid(&found), old);
    assert_eq!(age(&found), Some(Age::Older));
    assert_eq!(found.server.not_replaced, None);
    let updates = app.backend.subscribe();
    let when_idle = |wait| {
        app.backend.execute(Command::RestartServerWhenIdle(wait));
    };
    when_idle(true);
    status_where(&host, "the wait", |s| s.server.waits_for_idle).await;
    when_idle(false);
    status_where(&host, "the end of the wait", |s| !s.server.waits_for_idle).await;

    // Not even once it is idle.
    sleeping.end().await;
    let idle = |status: &HostStatus| {
        let other = status.server.other_build.as_ref();
        other.is_some_and(|other| other.cuts_off == CutsOff::Work(Default::default()))
    };
    status_where(&host, "an idle server", idle).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(pid(&host.status()), old);

    sleeping.write("sleep 60\n").await;
    status_where(&host, "work", |status| !idle(status)).await;
    when_idle(true);
    status_where(&host, "the wait", |s| s.server.waits_for_idle).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(pid(&host.status()), old, "it waits");
    sleeping.end().await;
    let new = status_where(&host, "the replacement", replaced(old)).await;
    assert_eq!(age(&new), None);
    assert!(!new.server.waits_for_idle);
    assert!(new.server.replaced_another);
    local_is(&updates, false).await;
    local_is(&updates, true).await;
}

/// Which it is told apart by not being started by an app, whatever its build.
#[tokio::test]
async fn the_users_own_older_server_is_not_replaced() {
    let home = tempfile::tempdir().unwrap();
    let mut server_options = ServerOptions::new(home.path().to_path_buf());
    server_options.host = "127.0.0.1".into();
    server_options.port = 0;
    let server = App::open(server_options).unwrap();
    let registry = server.default_registry();
    let server = server.serve(registry).await.unwrap();
    pretend_the_server_is(home.path(), Some(built(-1)));

    let (app, host) = open(home.path()).await;
    let found = host.status();
    assert_eq!(age(&found), Some(Age::Older));
    assert_eq!(pid(&found), std::process::id());
    assert!(!found.started_by_app && !found.server.replaced_another);
    drop((app, host));
    server.shutdown().await;
}

/// Starts the app with `program` in place of its own server.
async fn open_with(home: &Path, script: &str) -> (Launch, Arc<ServerControl>) {
    use std::os::unix::fs::PermissionsExt as _;
    let program = home.join("own-server");
    std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut options = options(home);
    options.separate.as_mut().unwrap().program = program;
    let opened = launch(tokio::runtime::Handle::current(), options);
    let app = within("the launch", opened).await.unwrap();
    let host = app.host.clone().unwrap();
    (app, host)
}

#[tokio::test]
async fn a_new_server_that_cannot_start_is_reported_and_not_tried_again() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    pretend_the_server_is(home.path(), Some(built(-1)));
    let starts = home.path().join("starts");
    let script = format!(
        "if [ \"$1\" = --version ]; then echo 'kiln-server {}'; exit; fi\n\
         echo start >> '{}'\necho 'the disk is full' >&2\nexit 1",
        Build::this(),
        starts.display()
    );

    let (_app, host) = open_with(home.path(), &script).await;

    let failed = host.status();
    assert_eq!(failed.hosting, Hosting::Stopped);
    let notice = failed.notice.unwrap();
    assert!(notice.contains("the disk is full"), "{notice}");
    assert!(!failed.server.replaced_another);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(host.status().hosting, Hosting::Stopped);
    assert_eq!(std::fs::read_to_string(starts).unwrap(), "start\n");
}

/// As with a `kiln-server` that was not rebuilt with the app: its place would be taken by another
/// older one, at every start.
#[tokio::test]
async fn an_older_server_stays_when_the_apps_own_is_missing_or_not_of_its_build() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let old = pid(&host.status());
    drop((app, host));
    pretend_the_server_is(home.path(), Some(built(-2)));

    for script in [format!("echo 'kiln-server {}'", built(-1)), "exit 1".into()] {
        let (_app, host) = open_with(home.path(), &script).await;
        let found = host.status();
        assert_eq!(pid(&found), old);
        let reason = found.server.not_replaced.unwrap();
        assert!(reason.contains("own-server"), "{reason}");
        let refused = host.restart_when_idle(true).await.unwrap_err();
        assert_eq!(refused, reason);
    }
}

/// `--remote-access`: for the server that this app starts too.
#[tokio::test]
async fn the_replacement_keeps_what_the_app_was_started_with() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    pretend_the_server_is(home.path(), Some(built(-1)));
    let mut options = options(home.path());
    options.exposure = Some(Exposure::NetworkAccessible);
    let opened = launch(tokio::runtime::Handle::current(), options);
    let app = within("the launch", opened).await.unwrap();
    let status = app.host.as_ref().unwrap().status();
    assert!(status.server.replaced_another);
    assert_eq!(status.exposure, Exposure::NetworkAccessible);
}

#[tokio::test]
async fn what_a_restart_of_a_server_from_another_build_would_cut_off_is_followed() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    pretend_the_server_is(home.path(), Some(built(1)));
    let (_app, host) = open(home.path()).await;
    let cuts_off = |accept: fn(&[String]) -> bool| {
        move |status: &HostStatus| {
            matches!(
                &status.server.other_build,
                Some(OtherBuild { cuts_off: CutsOff::Work(work), .. }) if accept(&work.commands)
            )
        }
    };
    let idle = status_where(&host, "an idle server", cuts_off(|c| c.is_empty())).await;

    let device = device(home.path(), idle.port).await;
    device_is_ready(&device, &idle.environment_id).await;
    let client = device.get(&idle.environment_id).unwrap();
    let terminals = client.terminals().unwrap();
    let terminal = TerminalRef::new("thread-1", "term-1");
    let shell = Shell::in_dir(home.path().display().to_string()).size(80, 24);
    terminals.open(&terminal, &shell).await.unwrap();
    terminals.write(&terminal, "sleep 60\n").await.unwrap();
    status_where(&host, "the command", cuts_off(|c| c == ["sleep"])).await;

    terminals.write(&terminal, "\u{3}").await.unwrap();
    status_where(&host, "its end", cuts_off(|c| c.is_empty())).await;
}

#[tokio::test]
async fn an_older_app_says_so_and_does_not_restart_a_server_whose_database_it_cannot_open() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    pretend_the_server_is(home.path(), Some(built(1)));
    let (app, host) = open(home.path()).await;
    let found = host.status();
    assert_eq!(age(&found), Some(Age::Newer));
    assert_eq!(found.server.cant_restart, None);
    // Idle, and yet.
    assert!(!found.server.replaced_another);
    let newer = pid(&found);
    drop((app, host));

    // As the newer build's migrations leave it.
    let database = rusqlite::Connection::open(home.path().join("state.sqlite")).unwrap();
    database.pragma_update(None, "user_version", 9999).unwrap();
    drop(database);
    let (_app, host) = open(home.path()).await;
    let found = host.status();
    assert_eq!(pid(&found), newer);
    let reason = found.server.cant_restart.clone().unwrap();
    assert!(reason.contains("newer build"), "{reason}");

    let refused = host.perform(ServerAction::Restart).await.unwrap_err();
    assert_eq!(refused, reason);
    assert_eq!(pid(&host.status()), pid(&found), "it still runs");
    assert!(home_lock::in_use(home.path()).unwrap().is_some());
}
