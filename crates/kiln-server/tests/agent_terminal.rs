//! A program the server runs itself in a thread's reserved terminal (`AGENT_TERMINAL_ID`):
//! clients see and use it over the ordinary terminal RPC, but only the server starts and ends it.

mod support;

use std::path::Path;
use std::time::Duration;

use kiln_protocol::terminal::AGENT_TERMINAL_ID;
use kiln_providers::process::Supervisor;
use kiln_providers::transport::LaunchSpec;
use kiln_server::terminal::{AgentExit, AgentLaunch, AgentRun, AgentStartError};
use serde_json::{Value, json};
use support::rpc::Rpc;
use support::{Harness, ws_schema_validator};

const THREAD: &str = "thread-1";
const DEADLINE: Duration = Duration::from_secs(20);

fn launch(program: &str, args: &[&str], cwd: &Path) -> AgentLaunch {
    AgentLaunch {
        thread_id: THREAD.into(),
        label: "Claude Code".into(),
        worktree_path: None,
        spec: LaunchSpec {
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: cwd.into(),
            env: Vec::new(),
            env_remove: Vec::new(),
            socket: None,
        },
    }
}

/// A stand-in CLI: `script` run by `/bin/sh`.
fn script(script: &str, cwd: &Path) -> AgentLaunch {
    launch("/bin/sh", &["-c", script], cwd)
}

fn target() -> Value {
    json!({"threadId": THREAD, "terminalId": AGENT_TERMINAL_ID})
}

fn with(mut base: Value, extra: Value) -> Value {
    base.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    base
}

async fn exit(run: AgentRun) -> AgentExit {
    tokio::time::timeout(DEADLINE, run.exited())
        .await
        .expect("the program ends")
}

/// Attaches and returns the stream with its snapshot.
async fn attach(rpc: &mut Rpc, extra: Value) -> (u64, Value) {
    let stream = rpc
        .subscribe("terminal.attach", with(target(), extra))
        .await;
    let first = rpc.next(stream).await;
    assert!(ws_schema_validator("TerminalAttachStreamEvent").is_valid(&first));
    assert_eq!(first["type"], "snapshot", "{first}");
    (stream, first["snapshot"].clone())
}

/// Reads the stream until its output (after `seen`) contains `needle`.
async fn until_output(rpc: &mut Rpc, stream: u64, mut seen: String, needle: &str) {
    while !seen.contains(needle) {
        let item = tokio::time::timeout(DEADLINE, rpc.next(stream))
            .await
            .unwrap_or_else(|_| panic!("no {needle:?} in {seen:?}"));
        seen += item["data"].as_str().unwrap_or_default();
    }
}

fn history(snapshot: &Value) -> String {
    snapshot["history"].as_str().unwrap().to_owned()
}

fn alive(pid: u32) -> bool {
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap()
        .stdout;
    state.first().is_some_and(|state| *state != b'Z')
}

async fn wait_gone(pid: u32) {
    let started = std::time::Instant::now();
    while alive(pid) {
        assert!(started.elapsed() < DEADLINE, "process {pid} still runs");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_program_runs_with_its_arguments_and_environment_and_no_shell() {
    let harness = Harness::start().await;
    let dir = tempfile::tempdir().unwrap();
    // A shell would expand and split these.
    let run = harness
        .server
        .terminals()
        .start_agent(launch(
            "/usr/bin/printf",
            &["<%s>", "$HOME; echo x", "a  b"],
            dir.path(),
        ))
        .unwrap();
    assert_eq!(exit(run).await, AgentExit::Exited { code: 0, signal: 0 });
    let mut rpc = harness.rpc().await;
    let (_, snapshot) = attach(&mut rpc, json!({})).await;
    assert_eq!(history(&snapshot), "<$HOME; echo x><a  b>");

    // The launch's own environment, over the terminal's.
    let mut env = launch("/usr/bin/env", &[], dir.path());
    env.spec.env = vec![("KILN_TEST_SET".into(), "yes it is".into())];
    env.spec.env_remove = vec!["HOME".into()];
    let run = harness.server.terminals().start_agent(env).unwrap();
    exit(run).await;
    let (_, snapshot) = attach(&mut rpc, json!({})).await;
    let env = history(&snapshot);
    let has = |line: &str| env.lines().any(|l| l.trim_end() == line);
    assert!(has("KILN_TEST_SET=yes it is"), "{env}");
    assert!(has("TERM_PROGRAM=t3code"), "{env}");
    assert!(!env.lines().any(|line| line.starts_with("HOME=")), "{env}");
}

#[tokio::test]
async fn clients_attach_type_resize_and_reattach() {
    let harness = Harness::start().await;
    let dir = tempfile::tempdir().unwrap();
    let run = harness
        .server
        .terminals()
        .start_agent(script(
            "echo ready; while read line; do echo \"got:$line $(stty size)\"; done",
            dir.path(),
        ))
        .unwrap();
    let mut rpc = harness.rpc().await;
    let (stream, snapshot) = attach(&mut rpc, json!({"cols": 90, "rows": 25})).await;
    assert_eq!(snapshot["status"], "running");
    assert_eq!(snapshot["pid"], run.pid);
    assert_eq!(snapshot["label"], "Claude Code");
    assert_eq!(snapshot["cols"], 90);
    until_output(&mut rpc, stream, history(&snapshot), "ready").await;

    rpc.ok(
        "terminal.resize",
        with(target(), json!({"cols": 100, "rows": 30})),
    )
    .await;
    rpc.ok("terminal.write", with(target(), json!({"data": "hello\n"})))
        .await;
    until_output(&mut rpc, stream, String::new(), "got:hello 30 100").await;

    // Another client gets what was printed so far, even one that asks for a restart.
    let mut late = harness.rpc().await;
    let (_, snapshot) = attach(
        &mut late,
        json!({"cwd": "/", "restartIfNotRunning": true, "cols": 100, "rows": 30}),
    )
    .await;
    assert!(history(&snapshot).contains("got:hello 30 100"));
    assert_eq!(snapshot["pid"], run.pid);
}

#[tokio::test]
async fn attaching_after_the_exit_shows_the_last_output_and_starts_nothing() {
    let harness = Harness::start().await;
    let dir = tempfile::tempdir().unwrap();
    let run = harness
        .server
        .terminals()
        .start_agent(script("echo last words; exit 3", dir.path()))
        .unwrap();
    assert_eq!(exit(run).await, AgentExit::Exited { code: 3, signal: 0 });

    let mut rpc = harness.rpc().await;
    for options in [
        json!({}),
        json!({"cwd": "/"}),
        json!({"cwd": "/", "restartIfNotRunning": true, "env": {"A": "b"}}),
        json!({"cwd": "/", "restartIfNotRunning": true, "stopOnSettle": true}),
        json!({"cwd": "/", "resume": true}),
    ] {
        let (_, snapshot) = attach(&mut rpc, options.clone()).await;
        assert_eq!(snapshot["status"], "exited", "{options}");
        assert_eq!(snapshot["exitCode"], 3);
        assert_eq!(snapshot["pid"], Value::Null);
        assert_eq!(history(&snapshot), "last words\r\n");
    }
}

#[tokio::test]
async fn clients_cannot_open_restart_or_close_it() {
    let harness = Harness::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut rpc = harness.rpc().await;
    let open = with(target(), json!({"cwd": dir.path()}));
    let refused = |error: Value| {
        // Not a typed error: T3's schema has none for this, and its clients could not decode it.
        assert_eq!(error["cause"][0]["_tag"], "Die", "{error}");
        assert_eq!(
            error["cause"][0]["defect"]["message"],
            "This terminal runs the thread's agent. Only Kiln can start, restart or close it."
        );
    };

    // Nothing ran there yet: neither opening nor attaching starts a shell.
    refused(rpc.call("terminal.open", open.clone()).await.unwrap_err());
    let early = rpc
        .subscribe(
            "terminal.attach",
            with(open.clone(), json!({"restartIfNotRunning": true})),
        )
        .await;
    assert_eq!(
        rpc.exit(early).await["cause"][0]["error"]["_tag"],
        "TerminalSessionLookupError"
    );

    let run = harness
        .server
        .terminals()
        .start_agent(script("echo up; read line; exit 4", dir.path()))
        .unwrap();
    refused(rpc.call("terminal.open", open.clone()).await.unwrap_err());
    refused(rpc.call("terminal.close", target()).await.unwrap_err());
    // Closing all of the thread's terminals closes the ordinary ones.
    rpc.ok(
        "terminal.open",
        json!({"threadId": THREAD, "terminalId": "term-1", "cwd": dir.path()}),
    )
    .await;
    rpc.ok("terminal.close", json!({"threadId": THREAD})).await;
    let meta = rpc.subscribe("subscribeTerminalMetadata", json!({})).await;
    let left = rpc.next(meta).await["terminals"].clone();
    assert_eq!(left.as_array().unwrap().len(), 1, "{left}");
    assert_eq!(left[0]["terminalId"], AGENT_TERMINAL_ID);
    assert_eq!(left[0]["pid"], run.pid);

    rpc.ok("terminal.write", with(target(), json!({"data": "\n"})))
        .await;
    assert_eq!(exit(run).await, AgentExit::Exited { code: 4, signal: 0 });
    refused(rpc.call("terminal.open", open).await.unwrap_err());
    refused(rpc.call("terminal.close", target()).await.unwrap_err());
    assert_eq!(attach(&mut rpc, json!({})).await.1["status"], "exited");
}

#[tokio::test]
async fn the_server_starts_it_again_once_it_has_ended() {
    let harness = Harness::start().await;
    let terminals = harness.server.terminals();
    let dir = tempfile::tempdir().unwrap();
    let first = terminals
        .start_agent(script("echo first; read line", dir.path()))
        .unwrap();
    let mut rpc = harness.rpc().await;
    let (stream, _) = attach(&mut rpc, json!({"cols": 70, "rows": 20})).await;

    // One that runs is never replaced.
    assert_eq!(
        terminals
            .start_agent(script("echo second", dir.path()))
            .unwrap_err(),
        AgentStartError::AlreadyRunning
    );
    assert!(alive(first.pid));

    // Kiln ending it is not the program exiting; its last output stays.
    terminals.stop_agent(THREAD);
    let pid = first.pid;
    assert_eq!(exit(first).await, AgentExit::Stopped);
    wait_gone(pid).await;
    let (_, snapshot) = attach(&mut rpc, json!({})).await;
    assert_eq!(snapshot["status"], "exited");
    assert!(history(&snapshot).contains("first"));

    // Whoever is attached follows the next one, at their size.
    let second = terminals
        .start_agent(script("stty size; read line", dir.path()))
        .unwrap();
    let restarted = rpc
        .next_matching(stream, |item| {
            item["type"] == "snapshot" && item["snapshot"]["pid"] == second.pid
        })
        .await;
    until_output(&mut rpc, stream, history(&restarted["snapshot"]), "20 70").await;

    // Closing it takes the terminal away too.
    let pid = second.pid;
    terminals.close_agent(THREAD);
    assert_eq!(exit(second).await, AgentExit::Stopped);
    wait_gone(pid).await;
    rpc.next_matching(stream, |item| item["type"] == "closed")
        .await;
    let gone = rpc.subscribe("terminal.attach", target()).await;
    assert_eq!(
        rpc.exit(gone).await["cause"][0]["error"]["_tag"],
        "TerminalSessionLookupError"
    );
}

#[tokio::test]
async fn a_program_that_cannot_start_says_why() {
    let harness = Harness::start().await;
    let terminals = harness.server.terminals();
    let dir = tempfile::tempdir().unwrap();
    let error = terminals
        .start_agent(launch("/no/such/claude", &[], dir.path()))
        .unwrap_err();
    let AgentStartError::Failed(message) = &error else {
        panic!("{error:?}");
    };
    assert!(message.contains("/no/such/claude"), "{message}");
    let mut rpc = harness.rpc().await;
    let (_, snapshot) = attach(&mut rpc, json!({"cwd": "/", "restartIfNotRunning": true})).await;
    assert_eq!(snapshot["status"], "error");
    assert_eq!(snapshot["error"], message.as_str());

    let missing = script("true", &dir.path().join("gone"));
    assert!(matches!(
        terminals.start_agent(missing),
        Err(AgentStartError::Failed(_))
    ));
}

#[tokio::test]
async fn stopping_the_server_ends_the_program_and_what_it_started() {
    let harness = Harness::start().await;
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    // Ignores the polite signals, and has a child that left its process group.
    let run = harness
        .server
        .terminals()
        .start_agent(script(
            r#"trap '' TERM HUP
perl -MPOSIX -e 'POSIX::setsid(); exec "sleep", "60"' &
away=$!
until [ "$(ps -o pgid= -p $away | tr -d ' ')" = "$away" ]; do sleep 0.05; done
echo $away > pids.tmp; mv pids.tmp pids
while true; do sleep 1; done"#,
            dir.path(),
        ))
        .unwrap();
    let started = std::time::Instant::now();
    while !pids.exists() {
        assert!(started.elapsed() < DEADLINE);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let away: u32 = std::fs::read_to_string(&pids)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let (terminals, pid) = (harness.server.terminals().clone(), run.pid);

    harness.server.shutdown().await;

    assert!(!alive(pid) && !alive(away), "outlived the server");
    assert_eq!(exit(run).await, AgentExit::Stopped);
    assert!(terminals.start_agent(script("true", dir.path())).is_err());
}

fn records(home: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(home.join("processes"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .collect()
}

#[tokio::test]
async fn a_program_left_by_a_crash_is_ended_at_the_next_start() {
    let harness = Harness::start().await;
    let dir = tempfile::tempdir().unwrap();
    let run = harness
        .server
        .terminals()
        .start_agent(script("read line; true", dir.path()))
        .unwrap();
    // Make its record look like one of a server that is gone.
    let record = records(harness.home.path()).pop().expect("a record");
    let mut entry: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(entry["process"]["pid"], run.pid);
    entry["owner"]["start"] = 1.into();
    std::fs::write(&record, entry.to_string()).unwrap();

    // What a server does as it starts.
    let next = Supervisor::persistent(harness.home.path().join("processes"));
    assert_eq!(next.recover().await, 1);
    let pid = run.pid;
    assert!(matches!(exit(run).await, AgentExit::Exited { .. }));
    assert!(!alive(pid));
}

#[tokio::test]
async fn an_ended_programs_record_goes_with_it() {
    let harness = Harness::start().await;
    let dir = tempfile::tempdir().unwrap();
    let run = harness
        .server
        .terminals()
        .start_agent(script("read line", dir.path()))
        .unwrap();
    assert_eq!(records(harness.home.path()).len(), 1);
    let mut rpc = harness.rpc().await;
    rpc.ok("terminal.write", with(target(), json!({"data": "\n"})))
        .await;
    exit(run).await;
    let started = std::time::Instant::now();
    while !records(harness.home.path()).is_empty() {
        assert!(started.elapsed() < DEADLINE, "the record stayed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
