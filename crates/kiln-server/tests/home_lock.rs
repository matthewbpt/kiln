//! One server per home: real `kiln-server serve` processes that want the same one.

mod support;

use std::time::{Duration, Instant};

use kiln_server::home_lock;
use kiln_server::runtime_state::RuntimeState;
use support::process::{DEADLINE, Server, serve};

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

/// How an app tells a crash from a stop when the server is not its child.
#[test]
fn only_a_server_that_did_not_shut_down_ended_abruptly() {
    let home = tempfile::tempdir().unwrap();
    let ended_abruptly = || home_lock::ended_abruptly(home.path()).unwrap();
    assert!(!ended_abruptly(), "none ran yet");

    let mut stopped = serve(home.path());
    let pid = stopped.listening(home.path()).pid;
    assert!(!ended_abruptly(), "it runs");
    // SAFETY: signals the server this test started.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert!(stopped.exit_status().success());
    assert!(!ended_abruptly(), "it was stopped");

    let mut killed = serve(home.path());
    killed.listening(home.path());
    // `kill -9`.
    drop(killed);
    // A program that it was just starting has a copy of the lock until it runs.
    let started = std::time::Instant::now();
    while !ended_abruptly() {
        assert!(started.elapsed() < DEADLINE, "it was killed");
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut next = serve(home.path());
    next.listening(home.path());
    assert!(!ended_abruptly(), "the next one runs");
}

/// For Settings: its version and build, and since when.
#[test]
fn a_running_server_says_what_it_is() {
    let home = tempfile::tempdir().unwrap();
    let before = chrono::Utc::now();
    let mut server = serve(home.path());
    let state = server.listening(home.path());

    assert_eq!(
        state.server_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(state.build.as_ref(), Some(kiln_build::Build::this()));
    let started = state.started_at.unwrap();
    assert!(started >= before && started <= chrono::Utc::now());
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
