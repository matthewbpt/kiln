//! `kiln-server serve` ends the processes of its providers when it is told to stop. The provider
//! here is a fake script; no real CLI runs.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

const DEADLINE: Duration = Duration::from_secs(60);

/// A provider that starts a child and a grandchild of its own group, records their pids, and
/// ignores SIGTERM.
const FAKE: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo "2.0.0 (Claude Code)"; exit 0; }
trap '' TERM
sleep 120 &
same=$!
perl -MPOSIX -e 'POSIX::setsid(); exec "sleep", "120"' &
away=$!
until [ "$(ps -o pgid= -p $away | tr -d ' ')" = "$away" ]; do sleep 0.05; done
echo "$$ $same $away" > "PIDS.$$"
mv "PIDS.$$" PIDS
wait
"#;

fn alive(pid: &str) -> bool {
    let state = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap()
        .stdout;
    state.first().is_some_and(|state| *state != b'Z')
}

/// Kills the server, should the test fail before it stops by itself.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < DEADLINE, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A home whose only provider is the fake, which writes its pids to `pids`.
struct World {
    dir: tempfile::TempDir,
    pids: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("kiln");
        std::fs::create_dir_all(&home).unwrap();
        let pids = dir.path().join("pids");
        let fake = dir.path().join("claude");
        std::fs::write(&fake, FAKE.replace("PIDS", pids.to_str().unwrap())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            home.join("settings.json"),
            json!({"providers": {
                "claudeAgent": {"binaryPath": fake},
                "codex": {"enabled": false},
                "antigravity": {"enabled": false},
                "vibe": {"enabled": false},
            }})
            .to_string(),
        )
        .unwrap();
        World { dir, pids }
    }

    fn serve(&self) -> Server {
        Server(
            Command::new(env!("CARGO_BIN_EXE_kiln-server"))
                .env("KILN_HOME", self.dir.path().join("kiln"))
                .env("HOME", self.dir.path())
                .env("SHELL", "/bin/sh")
                .args(["serve", "--host", "127.0.0.1", "--port", "0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    /// The pids of the fake the startup probe runs.
    fn started(&self) -> Vec<String> {
        wait_until("the provider to start", || self.pids.exists());
        let started = std::fs::read_to_string(&self.pids).unwrap();
        std::fs::remove_file(&self.pids).unwrap();
        let started: Vec<String> = started.split_whitespace().map(str::to_owned).collect();
        assert!(started.iter().all(|pid| alive(pid)));
        started
    }
}

fn left(pids: &[String]) -> Vec<&String> {
    pids.iter().filter(|pid| alive(pid)).collect()
}

fn ends_its_providers_on(signal: i32) {
    let world = World::new();
    let mut server = world.serve();
    let started = world.started();

    // SAFETY: signals the server this test started.
    unsafe { libc::kill(server.0.id() as libc::pid_t, signal) };

    let mut status = None;
    wait_until("the server to exit", || {
        status = server.0.try_wait().unwrap();
        status.is_some()
    });
    assert!(status.unwrap().success(), "{status:?}");
    assert!(left(&started).is_empty(), "outlived: {:?}", left(&started));
}

#[test]
fn sigterm_ends_the_providers() {
    ends_its_providers_on(libc::SIGTERM);
}

#[test]
fn sigint_ends_the_providers() {
    ends_its_providers_on(libc::SIGINT);
}

/// The terminal or SSH session that ran the server went away.
#[test]
fn sighup_ends_the_providers() {
    ends_its_providers_on(libc::SIGHUP);
}

/// They have ended by the time `kiln-server stop` returns.
#[test]
fn kiln_server_stop_ends_the_providers() {
    let world = World::new();
    let mut server = world.serve();
    let started = world.started();

    let stopped = Command::new(env!("CARGO_BIN_EXE_kiln-server"))
        .env("KILN_HOME", world.dir.path().join("kiln"))
        .env("HOME", world.dir.path())
        .env("SHELL", "/bin/sh")
        .arg("stop")
        .output()
        .unwrap();

    assert!(stopped.status.success(), "{stopped:?}");
    assert!(left(&started).is_empty(), "outlived: {:?}", left(&started));
    let mut status = None;
    wait_until("the server to exit", || {
        status = server.0.try_wait().unwrap();
        status.is_some()
    });
    assert!(status.unwrap().success(), "{status:?}");
}

#[test]
fn a_restart_ends_the_providers_a_killed_server_left() {
    let world = World::new();
    let server = world.serve();
    let orphans = world.started();
    // `kill -9`.
    drop(server);
    assert_eq!(
        left(&orphans).len(),
        orphans.len(),
        "nothing ran on the way out"
    );

    let mut next = world.serve();

    wait_until("the orphans to end", || left(&orphans).is_empty());
    // Its own providers must not outlive the test either.
    // SAFETY: signals the server this test started.
    unsafe { libc::kill(next.0.id() as libc::pid_t, libc::SIGTERM) };
    wait_until("the server to exit", || {
        next.0.try_wait().unwrap().is_some()
    });
}

/// A start that finds the home in use ends none of the running server's providers.
#[test]
fn a_refused_start_leaves_the_providers_running() {
    let world = World::new();
    let mut server = world.serve();
    let started = world.started();

    let mut refused = world.serve();
    let mut status = None;
    wait_until("the second server to be refused", || {
        status = refused.0.try_wait().unwrap();
        status.is_some()
    });
    assert!(!status.unwrap().success());
    assert_eq!(left(&started).len(), started.len());

    // SAFETY: signals the server this test started.
    unsafe { libc::kill(server.0.id() as libc::pid_t, libc::SIGTERM) };
    wait_until("the server to exit", || {
        server.0.try_wait().unwrap().is_some()
    });
}
