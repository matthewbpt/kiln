//! Kiln's private socket to `codex app-server`, with a real process: this test binary stands in
//! for `codex` (see [`stand_in_codex`]). The conversation itself is covered by the replays.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use kiln_providers::codex::socket::SocketLauncher;
use kiln_providers::codex::{CodexAdapter, CodexAdapterConfig};
use kiln_providers::process::Supervisor;
use kiln_providers::transport::{LaunchSpec, Launcher, ProcessLauncher, Transport};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const DEADLINE: Duration = Duration::from_secs(20);

/// A `codex` that behaves as `mode` says and notes each launch's arguments in `launches`.
struct StandIn {
    dir: tempfile::TempDir,
}

impl StandIn {
    fn new(mode: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{dir}/launches'\nfor last; do :; done\n\
             STAND_IN_MODE={mode} STAND_IN_LISTEN=\"$last\" STAND_IN_DIR='{dir}' \
             exec '{exe}' --exact stand_in_codex --ignored --nocapture\n",
            dir = dir.path().display(),
            exe = std::env::current_exe().unwrap().display(),
        );
        let program = dir.path().join("codex");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        StandIn { dir }
    }

    fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            program: self.dir.path().join("codex"),
            args: vec!["app-server".into()],
            cwd: self.dir.path().into(),
            env: Vec::new(),
            env_remove: Vec::new(),
            socket: None,
        }
    }

    fn launches(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("launches"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// The socket the latest launch was told to listen on.
    fn socket(&self) -> PathBuf {
        let launches = self.launches();
        launches
            .last()
            .unwrap()
            .split_once("unix://")
            .unwrap()
            .1
            .into()
    }

    fn pid(&self) -> i32 {
        let pid = std::fs::read_to_string(self.dir.path().join("pid")).unwrap();
        pid.parse().unwrap()
    }
}

fn launcher(processes: &Supervisor) -> SocketLauncher {
    SocketLauncher::new(Arc::new(ProcessLauncher::new(processes.clone())))
}

/// Sends a message and returns the stand-in's answer.
async fn ask(transport: &mut Transport, frame: Value) -> Value {
    transport.outbound.send(frame).await.unwrap();
    tokio::time::timeout(DEADLINE, transport.inbound.recv())
        .await
        .expect("an answer")
        .expect("still connected")
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < DEADLINE, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn alive(pid: i32) -> bool {
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap()
        .stdout;
    state.first().is_some_and(|state| *state != b'Z')
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Not a test: the program [`StandIn`] runs. `listen` answers over a WebSocket on its socket,
/// `linked` does too behind a symlink, as Codex 0.177 does, and ignores SIGTERM; `hangs_up`
/// closes the connection after one answer but keeps running; `old` knows only standard input
/// and output; `silent` never opens its socket.
#[tokio::test]
#[ignore = "run by the other tests as their codex"]
async fn stand_in_codex() {
    let (Ok(mode), Ok(listen), Ok(dir)) = (
        std::env::var("STAND_IN_MODE"),
        std::env::var("STAND_IN_LISTEN"),
        std::env::var("STAND_IN_DIR"),
    ) else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::write(dir.join("pid"), std::process::id().to_string()).unwrap();
    let Some(path) = listen.strip_prefix("unix://") else {
        let mut lines =
            tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(tokio::io::stdin()));
        while let Ok(Some(line)) = lines.next_line().await {
            // The test harness has left its own words on this line.
            println!("\n{}", answer(&line));
        }
        std::process::exit(0);
    };
    match mode.as_str() {
        "old" => {
            eprintln!("error: unexpected argument '--listen' found");
            std::process::exit(2);
        }
        "silent" => std::future::pending().await,
        _ => {}
    }
    let bound = if mode == "linked" {
        // SAFETY: only changes how this process takes a signal.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        let target = dir.join("real.sock");
        std::os::unix::fs::symlink(&target, path).unwrap();
        target
    } else {
        path.into()
    };
    let listener = tokio::net::UnixListener::bind(bound).unwrap();
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            socket.send(Message::text(answer(&text))).await.unwrap();
            if mode == "hangs_up" {
                break;
            }
        }
    }
}

fn answer(request: &str) -> String {
    let request: Value = serde_json::from_str(request).unwrap();
    json!({"id": request["id"], "result": {"data": [], "asked": request["method"]}}).to_string()
}

#[tokio::test]
async fn codex_is_reached_over_a_socket_only_its_user_can_open() {
    let codex = StandIn::new("listen");
    let processes = Supervisor::default();
    let mut transport = launcher(&processes).launch(codex.spec()).await.unwrap();

    let reply = ask(&mut transport, json!({"id": 1, "method": "ping"})).await;
    assert_eq!(reply["result"]["asked"], "ping");
    assert_eq!(codex.launches().len(), 1);
    let socket = codex.socket();
    let folder = socket.parent().unwrap().metadata().unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o700);

    processes.shutdown().await;
    assert!(!exists(&socket));
    assert!(!exists(socket.parent().unwrap()));
}

#[tokio::test]
async fn dropping_the_connection_ends_codex_and_removes_its_socket() {
    let codex = StandIn::new("listen");
    let transport = launcher(&Supervisor::default())
        .launch(codex.spec())
        .await
        .unwrap();
    let (socket, pid) = (codex.socket(), codex.pid());
    assert!(exists(&socket));

    drop(transport);

    eventually("codex ends", || !alive(pid)).await;
    eventually("the folder goes", || !exists(socket.parent().unwrap())).await;
}

/// Codex drains its turns on SIGTERM, so Kiln may have to kill it, and it can't tidy up.
#[tokio::test]
async fn a_killed_codexs_real_socket_is_removed_too() {
    let codex = StandIn::new("linked");
    let processes = Supervisor::default();
    let _transport = launcher(&processes).launch(codex.spec()).await.unwrap();
    let real = codex.dir.path().join("real.sock");
    assert!(exists(&real));

    processes.shutdown().await;

    assert!(!alive(codex.pid()));
    assert!(!exists(&real));
    assert!(!exists(codex.socket().parent().unwrap()));
}

#[tokio::test]
async fn a_socket_left_by_a_crash_is_cleared_and_does_not_prevent_a_start() {
    let codex = StandIn::new("linked");
    let registry = codex.dir.path().join("processes");
    let left = launcher(&Supervisor::persistent(registry.clone()))
        .launch(codex.spec())
        .await
        .unwrap();
    let stale = codex.socket();
    // As after kill -9 of Kiln: nothing runs on the way out.
    std::mem::forget(left);
    for record in std::fs::read_dir(&registry).unwrap() {
        let record = record.unwrap().path();
        let mut json: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        json["owner"]["start"] = 1.into();
        std::fs::write(&record, json.to_string()).unwrap();
    }

    let next = Supervisor::persistent(registry);
    assert_eq!(next.recover().await, 1);
    assert!(!exists(stale.parent().unwrap()));
    assert!(!exists(&codex.dir.path().join("real.sock")));

    let mut transport = launcher(&next).launch(codex.spec()).await.unwrap();
    ask(&mut transport, json!({"id": 1, "method": "ping"})).await;
    assert_ne!(codex.socket(), stale);
    next.shutdown().await;
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Launches a Codex whose socket doesn't work; returns the transport and what was logged.
async fn fall_back(codex: &StandIn, launcher: &SocketLauncher) -> (Transport, String) {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let transport = launcher.launch(codex.spec()).await.unwrap();
    drop(guard);
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    (transport, log)
}

#[tokio::test]
async fn a_codex_without_sockets_is_driven_over_stdio_and_the_log_says_why() {
    let codex = StandIn::new("old");
    let processes = Supervisor::default();

    let (mut transport, log) = fall_back(&codex, &launcher(&processes)).await;

    let reply = ask(&mut transport, json!({"id": 1, "method": "ping"})).await;
    assert_eq!(reply["result"]["asked"], "ping");
    assert_eq!(codex.launches().len(), 2);
    assert_eq!(codex.launches()[1], "app-server");
    assert!(
        log.contains("unexpected argument '--listen' found"),
        "{log}"
    );
    processes.shutdown().await;
}

#[tokio::test]
async fn a_socket_that_never_opens_is_given_up_on() {
    let codex = StandIn::new("silent");
    let processes = Supervisor::default();
    let launcher = launcher(&processes).with_patience(Duration::from_secs(2));

    let (mut transport, log) = fall_back(&codex, &launcher).await;

    ask(&mut transport, json!({"id": 1, "method": "ping"})).await;
    assert!(log.contains("did not open its socket"), "{log}");
    processes.shutdown().await;
}

/// The stand-in has the limits Codex has: 16 MiB in a frame and 64 MiB in a message. Going over
/// either closes the connection, and with it every thread.
#[tokio::test]
async fn a_message_too_large_for_codex_fails_alone() {
    let codex = StandIn::new("listen");
    let processes = Supervisor::default();
    let mut transport = launcher(&processes).launch(codex.spec()).await.unwrap();
    let sized = |id: u64, mib: usize| json!({"id": id, "method": "turn/start", "params": "x".repeat(mib << 20)});

    let images = ask(&mut transport, sized(1, 20)).await;
    assert_eq!(images["result"]["asked"], "turn/start");

    let too_large = ask(&mut transport, sized(2, 65)).await;
    assert_eq!(too_large["id"], 2);
    let message = too_large["error"]["message"].as_str().unwrap();
    assert!(message.contains("too large"), "{message}");

    let after = ask(&mut transport, json!({"id": 3, "method": "ping"})).await;
    assert_eq!(after["id"], 3);
    processes.shutdown().await;
}

/// `codex` accepts one transport, so the user's own choice stands.
#[tokio::test]
async fn launch_arguments_that_choose_a_transport_are_left_alone() {
    let codex = StandIn::new("listen");
    let processes = Supervisor::default();
    let mut spec = codex.spec();
    spec.args.push("--stdio".into());

    let mut transport = launcher(&processes).launch(spec).await.unwrap();

    ask(&mut transport, json!({"id": 1, "method": "ping"})).await;
    assert_eq!(codex.launches(), ["app-server --stdio"]);
    processes.shutdown().await;
}

/// Like Codex exiting: what waits is told, the old process goes and the next use starts another.
#[tokio::test]
async fn a_lost_connection_ends_codex_and_the_next_use_starts_another() {
    let codex = StandIn::new("hangs_up");
    let processes = Supervisor::default();
    let adapter = CodexAdapter::new(
        CodexAdapterConfig {
            binary_path: codex.dir.path().join("codex"),
            ..Default::default()
        },
        Arc::new(launcher(&processes)),
    );
    // The stand-in answers `initialize`, then hangs up.
    let lost = adapter.probe_models(codex.dir.path().into()).await;
    assert!(lost.is_err());
    let first = codex.pid();
    eventually("the first codex ends", || !alive(first)).await;

    let _ = adapter.probe_models(codex.dir.path().into()).await;
    assert_eq!(codex.launches().len(), 2);
    assert_ne!(codex.pid(), first);
    processes.shutdown().await;
}
