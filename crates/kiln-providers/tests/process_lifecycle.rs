//! Provider processes and everything they start must end with Kiln, or at its next start.
//! These tests only ever signal processes they spawned.

use std::path::Path;
use std::time::{Duration, Instant};

use kiln_providers::process::Supervisor;
use kiln_providers::transport::{LaunchSpec, Launcher, ProcessLauncher, Transport};

const DEADLINE: Duration = Duration::from_secs(20);

/// A fake provider that ignores SIGTERM, as does its child in the same group. It also starts a
/// grandchild that leaves the group, as agent CLIs do for their shell tools. It says their pids.
const FAKE: &str = r#"
trap '' TERM
sleep 60 &
same=$!
perl -MPOSIX -e 'POSIX::setsid(); exec "sleep", "60"' &
away=$!
# Say nothing until it has left the group.
until [ "$(ps -o pgid= -p $away | tr -d ' ')" = "$away" ]; do sleep 0.05; done
echo "{\"pids\":[$$,$same,$away]}"
wait
"#;

async fn launch(supervisor: &Supervisor, dir: &Path) -> (Transport, Vec<i32>) {
    let spec = LaunchSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), FAKE.into()],
        cwd: dir.into(),
        env: Vec::new(),
        env_remove: Vec::new(),
        socket: None,
    };
    let mut transport = ProcessLauncher::new(supervisor.clone())
        .launch(spec)
        .await
        .unwrap();
    let frame = tokio::time::timeout(DEADLINE, transport.inbound.recv())
        .await
        .expect("the fake provider speaks")
        .unwrap();
    let pids = frame["pids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pid| pid.as_i64().unwrap() as i32)
        .collect();
    (transport, pids)
}

/// Running. A zombie has exited and only awaits its parent.
fn alive(pid: i32) -> bool {
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap()
        .stdout;
    state.first().is_some_and(|state| *state != b'Z')
}

async fn assert_gone(pids: &[i32]) {
    let started = Instant::now();
    while pids.iter().any(|pid| alive(*pid)) {
        let left: Vec<_> = pids.iter().filter(|pid| alive(**pid)).collect();
        assert!(
            started.elapsed() < DEADLINE,
            "still alive: {left:?} of {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn shutdown_ends_the_whole_tree() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::default();
    let (_transport, pids) = launch(&supervisor, dir.path()).await;

    tokio::time::timeout(DEADLINE, supervisor.shutdown())
        .await
        .expect("shutdown returns");

    assert_gone(&pids).await;
}

#[tokio::test]
async fn dropping_the_transport_ends_the_whole_tree() {
    let dir = tempfile::tempdir().unwrap();
    let (transport, pids) = launch(&Supervisor::default(), dir.path()).await;

    drop(transport);

    assert_gone(&pids).await;
}

#[tokio::test]
async fn nothing_starts_after_shutdown() {
    let supervisor = Supervisor::default();
    supervisor.shutdown().await;
    let spawned = supervisor.spawn(tokio::process::Command::new("sleep").arg("60"));
    assert!(spawned.is_err());
}

fn records(dir: &Path) -> Vec<std::path::PathBuf> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

/// Makes the record look like it was left by a server that is gone.
fn disown(record: &Path) -> serde_json::Value {
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    json["owner"]["start"] = 1.into();
    std::fs::write(record, json.to_string()).unwrap();
    json
}

#[tokio::test]
async fn a_record_lasts_as_long_as_its_process() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("processes");
    let supervisor = Supervisor::persistent(registry.clone());
    let (transport, pids) = launch(&supervisor, dir.path()).await;
    assert_eq!(records(&registry).len(), 1);

    drop(transport);
    assert_gone(&pids).await;

    let started = Instant::now();
    while !records(&registry).is_empty() {
        assert!(started.elapsed() < DEADLINE, "the record stayed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn recovery_ends_the_survivors_of_a_server_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("processes");
    let (transport, pids) = launch(&Supervisor::persistent(registry.clone()), dir.path()).await;
    // As after kill -9: nothing runs on the way out.
    std::mem::forget(transport);
    disown(&records(&registry)[0]);

    let next = Supervisor::persistent(registry.clone());
    let ended = tokio::time::timeout(DEADLINE, next.recover())
        .await
        .expect("recovery returns");

    assert_eq!(ended, 1);
    assert_gone(&pids).await;
    assert!(records(&registry).is_empty());
}

#[tokio::test]
async fn recovery_leaves_the_processes_of_a_running_server() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("processes");
    let supervisor = Supervisor::persistent(registry.clone());
    let (_transport, pids) = launch(&supervisor, dir.path()).await;

    let other = Supervisor::persistent(registry.clone());
    let ended = other.recover().await;

    assert_eq!(ended, 0);
    assert!(pids.iter().all(|pid| alive(*pid)));
    assert_eq!(records(&registry).len(), 1);
    assert!(other.others_running().await);
    assert!(!supervisor.others_running().await, "its own");
    supervisor.shutdown().await;
    assert_gone(&pids).await;
    assert!(!other.others_running().await);
}

/// A reused pid: the number is recorded, but the process now holding it is another one.
#[tokio::test]
async fn recovery_leaves_a_process_that_does_not_match_its_record() {
    for field in ["start", "command"] {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("processes");
        let (transport, pids) = launch(&Supervisor::persistent(registry.clone()), dir.path()).await;
        let record = records(&registry)[0].clone();
        let mut json = disown(&record);
        if field == "start" {
            json["process"]["start"] = 1.into();
        } else {
            json["process"]["exe"] = "/usr/bin/somebody-else".into();
            json["process"]["args_hash"] = 1.into();
        }
        std::fs::write(&record, json.to_string()).unwrap();

        let ended = Supervisor::persistent(registry.clone()).recover().await;

        assert_eq!(ended, 0, "{field}");
        assert!(pids.iter().all(|pid| alive(*pid)), "{field}");
        assert!(records(&registry).is_empty(), "{field}: the stale record");
        drop(transport);
        assert_gone(&pids).await;
    }
}

#[tokio::test]
async fn recovery_clears_records_of_processes_that_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("processes");
    let (transport, pids) = launch(&Supervisor::persistent(registry.clone()), dir.path()).await;
    let record = records(&registry)[0].clone();
    let json = disown(&record);
    drop(transport);
    assert_gone(&pids).await;
    let started = Instant::now();
    while !records(&registry).is_empty() {
        assert!(started.elapsed() < DEADLINE);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::write(&record, json.to_string()).unwrap();

    assert_eq!(Supervisor::persistent(registry.clone()).recover().await, 0);
    assert!(records(&registry).is_empty());
}
