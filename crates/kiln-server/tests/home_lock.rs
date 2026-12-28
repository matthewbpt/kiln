//! One server per home: real `kiln-server serve` processes that want the same one.

use std::io::Read as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kiln_server::runtime_state::{self, RuntimeState};

const DEADLINE: Duration = Duration::from_secs(20);

/// Killed with the test, should it still run.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(home: &Path) -> Server {
    // No provider: this is about the server alone.
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("settings.json"),
        r#"{"providers": {"claudeAgent": {"enabled": false}, "codex": {"enabled": false},
            "antigravity": {"enabled": false}, "vibe": {"enabled": false}}}"#,
    )
    .unwrap();
    Server(
        Command::new(env!("CARGO_BIN_EXE_kiln-server"))
            .env("KILN_HOME", home)
            .env("HOME", home)
            .env("SHELL", "/bin/sh")
            .args(["serve", "--host", "127.0.0.1", "--port", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

impl Server {
    fn runs(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    /// Waits until this process says where it listens.
    fn listening(&mut self, home: &Path) -> RuntimeState {
        let started = Instant::now();
        loop {
            if let Some(state) = runtime_state::read(home)
                && state.pid == self.0.id()
                && state.port != 0
            {
                return state;
            }
            assert!(self.runs(), "it stopped");
            assert!(started.elapsed() < DEADLINE, "never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for a refused start to end, and returns what it said.
    fn refusal(&mut self) -> String {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < DEADLINE, "it was not refused");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(!status.success());
        let mut said = String::new();
        let mut stderr = self.0.stderr.take().unwrap();
        stderr.read_to_string(&mut said).unwrap();
        said
    }
}

fn assert_names(said: &str, running: &RuntimeState) {
    let (pid, port) = (running.pid, running.port);
    assert!(said.contains(&format!("process ID {pid}")), "{said}");
    assert!(said.contains(&format!("port {port}")), "{said}");
}

#[test]
fn a_second_server_is_refused_and_told_which_one_runs() {
    let home = tempfile::tempdir().unwrap();
    let mut first = serve(home.path());
    let running = first.listening(home.path());
    let said = serve(home.path()).refusal();
    assert_names(&said, &running);
}

#[test]
fn starts_at_the_same_moment_give_one_server_and_the_others_name_it() {
    let home = tempfile::tempdir().unwrap();
    let mut servers: Vec<Server> = (0..4).map(|_| serve(home.path())).collect();
    let started = Instant::now();
    while servers.iter_mut().map(Server::runs).filter(|r| *r).count() > 1 {
        assert!(started.elapsed() < DEADLINE, "several run");
        std::thread::sleep(Duration::from_millis(20));
    }
    let winner = servers.iter_mut().position(Server::runs).expect("one runs");
    let mut winner = servers.remove(winner);
    let running = winner.listening(home.path());
    for mut refused in servers {
        assert_names(&refused.refusal(), &running);
    }
}

#[test]
fn a_killed_server_leaves_its_home_usable() {
    let home = tempfile::tempdir().unwrap();
    let mut first = serve(home.path());
    first.listening(home.path());
    // `kill -9`.
    drop(first);
    let mut next = serve(home.path());
    next.listening(home.path());
}

#[test]
fn servers_of_different_homes_run_side_by_side() {
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let mut servers = homes.each_ref().map(|home| serve(home.path()));
    let ports = [0, 1].map(|n| servers[n].listening(homes[n].path()).port);
    assert_ne!(ports[0], ports[1]);
    for server in &mut servers {
        assert!(server.runs());
    }
}
