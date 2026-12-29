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
use kiln_server::control::{CONTROL_SOCKET, Reply, Work};
use kiln_server::{App, ServerOptions, detached, home_lock, runtime_state};
use separate::{StopsServer, pause, status_where, within, without_providers};

/// No provider: this is about the server alone. Its login shell is a plain `/bin/sh` with the
/// home's own profile.
fn options(home: &Path) -> LaunchOptions {
    without_providers(home);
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

/// Stands between the app and the server's control socket.
struct Between {
    home: std::path::PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Between {
    fn drop(&mut self) {
        self.task.abort();
        // For the server's end after the test.
        let _ = std::fs::rename(self.home.join("s"), self.home.join(CONTROL_SOCKET));
    }
}

impl Between {
    /// `answer`: instead of the server, to a request of this type.
    fn new(home: &Path, answer: impl Fn(&str) -> Option<Reply> + Send + 'static) -> Between {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::{UnixListener, UnixStream};
        let (socket, server) = (home.join(CONTROL_SOCKET), home.join("s"));
        std::fs::rename(&socket, &server).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let task = tokio::spawn(async move {
            loop {
                let (app, _) = listener.accept().await.unwrap();
                let (from_app, mut to_app) = app.into_split();
                let Ok(Some(request)) = BufReader::new(from_app).lines().next_line().await else {
                    continue;
                };
                let kind: serde_json::Value = serde_json::from_str(&request).unwrap();
                let reply = match answer(kind["type"].as_str().unwrap()) {
                    Some(reply) => serde_json::to_string(&reply).unwrap(),
                    None => {
                        let server = UnixStream::connect(&server).await.unwrap();
                        let (from_server, mut to_server) = server.into_split();
                        let request = format!("{request}\n");
                        to_server.write_all(request.as_bytes()).await.unwrap();
                        let mut replies = BufReader::new(from_server).lines();
                        replies.next_line().await.unwrap().unwrap()
                    }
                };
                let _ = to_app.write_all(format!("{reply}\n").as_bytes()).await;
            }
        });
        Between {
            home: home.to_owned(),
            task,
        }
    }
}

/// Between the server's answer that nothing runs and the stop.
#[tokio::test]
async fn work_that_starts_after_the_look_is_asked_about_and_not_cut_off() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let _sleeping = Sleeping::start(home.path(), &host).await;
    let before = pid(&host.status());
    let _between = Between::new(home.path(), |request| {
        (request == "work").then(|| Reply::Work(Work::default()))
    });

    let updates = app.backend.subscribe();
    for action in [ServerAction::Restart, ServerAction::Stop] {
        app.backend.execute(Command::ControlServer {
            action,
            confirmed: false,
        });
        let work = within("the question", async {
            loop {
                if let Update::ConfirmServerAction { action: of, work } =
                    updates.recv().await.unwrap()
                {
                    assert_eq!(of, action);
                    return work;
                }
            }
        })
        .await;
        assert_eq!(work.unwrap().commands.len(), 1);
    }
    app.backend
        .execute(Command::StopServer { confirmed: false });
    let work = within("the question", async {
        loop {
            match updates.recv().await.unwrap() {
                Update::ServerStopCutsOff(work) => return work,
                Update::ServerStopped(result) => panic!("{result:?}"),
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(work.unwrap().commands.len(), 1);
    assert_eq!(pid(&host.status()), before);
    assert_eq!(host.status().server.action, None);
}

#[tokio::test]
async fn settings_restarts_and_stops_an_idle_server_without_asking() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let before = pid(&host.status());
    let unasked = |action| {
        app.backend.execute(Command::ControlServer {
            action,
            confirmed: false,
        })
    };

    unasked(ServerAction::Restart);
    let restarted = status_where(&host, "the restart", |status| {
        status.hosting == Hosting::Attached
            && status.server.action.is_none()
            && pid(status) != before
    })
    .await;
    assert!(restarted.server.process.is_some());

    unasked(ServerAction::Stop);
    status_where(&host, "the stop", |status| {
        status.hosting == Hosting::Stopped && status.server.action.is_none()
    })
    .await;
    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
}

/// It can't promise that nothing starts, so the user decides.
#[tokio::test]
async fn a_server_from_before_the_careful_stop_is_asked_about_and_can_be_stopped() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    let (app, host) = open(home.path()).await;
    let _between = Between::new(home.path(), |request| {
        (request == "stopIfIdle").then(|| Reply::Refused {
            reason: "this server doesn't know the request: unknown variant".to_owned(),
        })
    });
    let updates = app.backend.subscribe();
    let stop = |confirmed| {
        app.backend.execute(Command::StopServer { confirmed });
        let updates = updates.clone();
        within("the answer", async move {
            loop {
                match updates.recv().await.unwrap() {
                    Update::ServerStopCutsOff(work) => return Err(work),
                    Update::ServerStopped(result) => return Ok(result),
                    _ => {}
                }
            }
        })
    };

    assert_eq!(stop(false).await, Err(None));
    assert_eq!(host.status().hosting, Hosting::Attached);
    assert_eq!(stop(true).await, Ok(Ok(())));
    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);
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

/// The app's own server program, which holds `--version` up until it is let go on.
struct SlowProgram {
    dir: tempfile::TempDir,
}

impl SlowProgram {
    fn new() -> SlowProgram {
        use std::os::unix::fs::PermissionsExt as _;
        let slow = SlowProgram {
            dir: tempfile::tempdir().unwrap(),
        };
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then\n\
             touch '{asked}'; until [ -e '{go}' ]; do sleep 0.05; done\nfi\nexec '{server}' \"$@\"\n",
            asked = slow.file("asked").display(),
            go = slow.file("go").display(),
            server = separate::server(false).program.display(),
        );
        std::fs::write(slow.file("kiln-server"), script).unwrap();
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(slow.file("kiln-server"), executable).unwrap();
        slow
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    /// Starts the app with this program.
    async fn open(&self, home: &Path) -> (Launch, Arc<ServerControl>) {
        let mut options = options(home);
        options.separate.as_mut().unwrap().program = self.file("kiln-server");
        let opened = launch(tokio::runtime::Handle::current(), options);
        let app = within("the launch", opened).await.unwrap();
        let host = app.host.clone().unwrap();
        (app, host)
    }

    async fn asked(&self) {
        let asked = async {
            while !self.file("asked").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        within("the question for its version", asked).await;
    }

    fn go(&self) {
        std::fs::write(self.file("go"), "").unwrap();
    }
}

/// Between an older app's look at the server's age and its request to stop.
#[tokio::test]
async fn an_app_leaves_the_server_alone_that_another_app_has_put_in_the_place_of_the_older_one() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    pretend_the_server_is(home.path(), Some(built(-1)));
    let program = SlowProgram::new();

    let (slow, new) = tokio::join!(program.open(home.path()), async {
        program.asked().await;
        let (app, host) = open(home.path()).await;
        assert!(host.status().server.replaced_another);
        let new = pid(&host.status());
        drop((app, host));
        // Newer than the app that is still looking.
        pretend_the_server_is(home.path(), Some(built(1)));
        program.go();
        new
    });

    let (app, host) = slow;
    let attached = |status: &HostStatus| {
        status.hosting == Hosting::Attached
            && status.server.process.as_ref().map(|process| process.pid) == Some(new)
    };
    let found = status_where(&host, "the other app's server", attached).await;
    assert_eq!(age(&found), Some(Age::Newer));
    assert_eq!(found.server.not_replaced, None);
    local_is(&app.backend.subscribe(), true).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(attached(&host.status()), "{:?}", host.status());
}

/// The user chose it for the server that the app showed then.
#[tokio::test]
async fn a_restart_when_idle_is_not_carried_over_to_another_server() {
    let home = tempfile::tempdir().unwrap();
    let _ends = StopsServer(home.path());
    drop(open(home.path()).await);
    pretend_the_server_is(home.path(), Some(built(1)));
    let program = SlowProgram::new();
    let (_app, host) = program.open(home.path()).await;

    let (chosen, new) = tokio::join!(host.restart_when_idle(true), async {
        program.asked().await;
        let (_other_app, other) = open(home.path()).await;
        let restarted = other.perform(ServerAction::Restart);
        within("the restart", restarted).await.unwrap();
        let new = pid(&other.status());
        pretend_the_server_is(home.path(), Some(built(1)));
        let shown = |status: &HostStatus| {
            status.server.process.as_ref().map(|process| process.pid) == Some(new)
        };
        status_where(&host, "the other app's server", shown).await;
        program.go();
        new
    });

    let error = chosen.unwrap_err();
    assert!(error.contains("another server"), "{error}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(pid(&host.status()), new);
    assert!(!host.status().server.waits_for_idle);
}

/// Lets a paused server go on when dropped.
struct Paused(i32);

impl Drop for Paused {
    fn drop(&mut self) {
        // SAFETY: a plain syscall, on a server this test started.
        unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

/// The server has been asked to stop if it is idle, but has not answered yet.
#[tokio::test]
async fn a_cancelled_restart_either_does_not_happen_or_is_said_to_have_begun() {
    for busy in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let _ends = StopsServer(home.path());
        drop(open(home.path()).await);
        pretend_the_server_is(home.path(), Some(built(1)));
        let (_app, host) = open(home.path()).await;
        let sleeping = match busy {
            true => Some(Sleeping::start(home.path(), &host).await),
            false => None,
        };
        let old = pid(&host.status());
        // Paused only then, so that the app doesn't wait for the answer to something else.
        let (asked, mut question) = tokio::sync::mpsc::unbounded_channel();
        let between = Between::new(home.path(), move |request| {
            if request == "stopIfIdle" && !asked.is_closed() {
                pause(old as i32);
                let _ = asked.send(Paused(old as i32));
            }
            None
        });
        host.restart_when_idle(true).await.unwrap();
        let paused = within("the question", question.recv()).await.unwrap();
        question.close();

        let (cancelled, ()) = tokio::join!(host.restart_when_idle(false), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(paused);
        });

        match sleeping {
            Some(sleeping) => {
                cancelled.unwrap();
                sleeping.end().await;
                tokio::time::sleep(Duration::from_secs(3)).await;
                assert_eq!(pid(&host.status()), old);
                assert!(!host.status().server.waits_for_idle);
            }
            None => {
                let error = cancelled.unwrap_err();
                assert!(error.contains("already begun"), "{error}");
                status_where(&host, "the restart", replaced(old)).await;
                // The new server has a socket of its own in its place.
                std::fs::remove_file(home.path().join("s")).unwrap();
            }
        }
        drop(between);
    }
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
