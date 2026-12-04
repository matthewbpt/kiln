//! Server-side terminals over the real WebSocket RPC: open, attach, write, resize, clear, close,
//! replay on reattach, scopes and process cleanup. Shells are `/bin/sh` for determinism.

mod support;

use std::time::Duration;

use kiln_protocol::auth::AuthScope;
use serde_json::{Value, json};
use support::rpc::Rpc;
use support::{Harness, ws_schema_validator};

const THREAD: &str = "thread-1";

/// Open payload: a plain `/bin/sh` with a short prompt, in `cwd`.
fn open_payload(terminal: &str, cwd: &str) -> Value {
    json!({
        "threadId": THREAD, "terminalId": terminal, "cwd": cwd, "cols": 80, "rows": 24,
        "env": {"T3CODE_TERMINAL_SHELL": "/bin/sh", "PS1": "$ ", "ENV": ""},
    })
}

fn target(terminal: &str) -> Value {
    json!({"threadId": THREAD, "terminalId": terminal})
}

fn with(mut base: Value, extra: Value) -> Value {
    base.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    base
}

fn cwd() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().display().to_string();
    (dir, path)
}

/// Reads stream items until the output seen so far contains `needle`; returns every item.
async fn until_output(rpc: &mut Rpc, stream: u64, needle: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let mut seen = String::new();
    loop {
        let item = tokio::time::timeout(Duration::from_secs(10), rpc.next(stream))
            .await
            .unwrap_or_else(|_| panic!("no {needle:?} in {seen:?}"));
        match item["type"].as_str() {
            Some("output") => seen += item["data"].as_str().unwrap(),
            Some("snapshot") => seen += item["snapshot"]["history"].as_str().unwrap(),
            _ => {}
        }
        items.push(item);
        if seen.contains(needle) {
            return items;
        }
    }
}

fn alive(pid: u64) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

async fn wait_gone(pid: u64) {
    for _ in 0..100 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("process {pid} is still running");
}

#[tokio::test]
async fn open_attach_write_resize_clear_and_close() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();

    let snapshot = rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    assert_eq!(snapshot["status"], "running");
    assert_eq!(snapshot["cwd"], cwd.as_str());
    assert_eq!(snapshot["label"], "Terminal 1");
    assert_eq!(
        (snapshot["cols"].as_u64(), snapshot["rows"].as_u64()),
        (Some(80), Some(24))
    );
    assert!(snapshot["pid"].as_u64().unwrap() > 0);

    let stream = rpc.subscribe("terminal.attach", target("term-1")).await;
    let first = rpc.next(stream).await;
    assert_eq!(first["type"], "snapshot");
    assert_eq!(first["snapshot"]["terminalId"], "term-1");

    // Input reaches the shell and its output streams back.
    rpc.ok(
        "terminal.write",
        with(
            target("term-1"),
            json!({"data": "printf 'mark-%s\\n' er\n"}),
        ),
    )
    .await;
    let items = until_output(&mut rpc, stream, "mark-er\r\n").await;
    let validator = ws_schema_validator("TerminalAttachStreamEvent");
    for item in &items {
        assert!(validator.is_valid(item), "{item}");
        assert_eq!(item["threadId"], THREAD);
    }
    // Sequence numbers only go up.
    let sequences: Vec<u64> = items
        .iter()
        .filter_map(|i| i["sequence"].as_u64())
        .collect();
    assert!(sequences.windows(2).all(|w| w[0] < w[1]), "{sequences:?}");

    // Resize reaches the PTY and every renderer hears of it as an activity event.
    rpc.ok(
        "terminal.resize",
        with(target("term-1"), json!({"cols": 100, "rows": 30})),
    )
    .await;
    let activity = rpc
        .next_matching(stream, |item| item["type"] == "activity")
        .await;
    assert_eq!(
        (activity["cols"].as_u64(), activity["rows"].as_u64()),
        (Some(100), Some(30))
    );
    rpc.ok(
        "terminal.write",
        with(target("term-1"), json!({"data": "stty size\n"})),
    )
    .await;
    until_output(&mut rpc, stream, "30 100\r\n").await;

    // Clear drops the replay history.
    rpc.ok("terminal.clear", target("term-1")).await;
    let cleared = rpc
        .next_matching(stream, |item| item["type"] == "cleared")
        .await;
    assert!(ws_schema_validator("TerminalAttachStreamEvent").is_valid(&cleared));

    // Close ends the process, announces it, and the terminal is gone.
    let pid = rpc.ok("terminal.open", open_payload("term-1", &cwd)).await["pid"]
        .as_u64()
        .unwrap();
    rpc.ok("terminal.close", target("term-1")).await;
    let closed = rpc
        .next_matching(stream, |item| item["type"] == "closed")
        .await;
    assert_eq!(closed["terminalId"], "term-1");
    wait_gone(pid).await;
    let lookup = rpc
        .call(
            "terminal.write",
            with(target("term-1"), json!({"data": "x"})),
        )
        .await
        .unwrap_err();
    assert_eq!(
        lookup["cause"][0]["error"]["_tag"],
        "TerminalSessionLookupError"
    );
}

#[tokio::test]
async fn reattaching_replays_the_buffered_output_without_terminal_queries() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();
    rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    let live = rpc.subscribe("terminal.attach", target("term-1")).await;
    rpc.next(live).await;
    // A device status query (ESC [ 6 n) in the output must not be replayed.
    rpc.ok(
        "terminal.write",
        with(
            target("term-1"),
            json!({"data": "printf 'a\\033[6nb-mark\\n'\n"}),
        ),
    )
    .await;
    // The query is part of the live stream...
    let items = until_output(&mut rpc, live, "b-mark\r\n").await;
    let live_text: String = items.iter().filter_map(|i| i["data"].as_str()).collect();
    assert!(live_text.contains("\u{1b}[6n"), "{live_text:?}");

    // ...and a second client attaching late gets history, minus the query.
    let mut late = harness.rpc().await;
    let replay = late.subscribe("terminal.attach", target("term-1")).await;
    let snapshot = late.next(replay).await;
    assert_eq!(snapshot["type"], "snapshot");
    let history = snapshot["snapshot"]["history"].as_str().unwrap();
    assert!(history.contains("ab-mark\r\n"), "{history:?}");
    assert!(!history.contains("\u{1b}[6n"));
    let sequence = snapshot["snapshot"]["sequence"].as_u64().unwrap();

    // Later output reaches both, numbered after the snapshot.
    rpc.ok(
        "terminal.write",
        with(
            target("term-1"),
            json!({"data": "printf 'later-%s\\n' x\n"}),
        ),
    )
    .await;
    let items = until_output(&mut late, replay, "later-x\r\n").await;
    assert!(
        items
            .iter()
            .all(|i| i["sequence"].as_u64().unwrap() > sequence)
    );
    until_output(&mut rpc, live, "later-x\r\n").await;

    // observe is the read-only view of the same terminal.
    let observed = late.subscribe("terminal.observe", target("term-1")).await;
    let snapshot = late.next(observed).await;
    assert!(
        snapshot["snapshot"]["history"]
            .as_str()
            .unwrap()
            .contains("later-x")
    );
}

#[tokio::test]
async fn a_shell_that_exits_reports_its_code_and_can_be_restarted() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();
    let first = rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    let stream = rpc.subscribe("terminal.attach", target("term-1")).await;
    rpc.next(stream).await;
    rpc.ok(
        "terminal.write",
        with(target("term-1"), json!({"data": "exit 3\n"})),
    )
    .await;
    let exited = rpc
        .next_matching(stream, |item| item["type"] == "exited")
        .await;
    assert_eq!(
        (exited["exitCode"].as_i64(), exited["exitSignal"].as_i64()),
        (Some(3), Some(0))
    );
    assert!(ws_schema_validator("TerminalAttachStreamEvent").is_valid(&exited));

    // Writing to an exited terminal is accepted and ignored.
    rpc.ok(
        "terminal.write",
        with(target("term-1"), json!({"data": "x"})),
    )
    .await;
    // Opening it again starts a new shell and every attached stream sees the new snapshot.
    let second = rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    assert_eq!(second["status"], "running");
    assert_ne!(second["pid"], first["pid"]);
    let restarted = rpc
        .next_matching(stream, |item| item["type"] == "snapshot")
        .await;
    assert_eq!(restarted["snapshot"]["pid"], second["pid"]);
}

#[tokio::test]
async fn typed_errors_match_t3() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();
    let tag = |exit: &Value| {
        exit["cause"][0]["error"]["_tag"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let missing = rpc
        .call(
            "terminal.open",
            open_payload("term-1", "/definitely/not/here"),
        )
        .await
        .unwrap_err();
    assert_eq!(tag(&missing), "TerminalCwdNotFoundError");
    assert_eq!(missing["cause"][0]["error"]["cwd"], "/definitely/not/here");
    let file = rpc
        .call("terminal.open", open_payload("term-1", "/etc/hosts"))
        .await
        .unwrap_err();
    assert_eq!(tag(&file), "TerminalCwdNotDirectoryError");

    for method in ["terminal.write", "terminal.clear"] {
        let payload = with(target("nope"), json!({"data": "x"}));
        assert_eq!(
            tag(&rpc.call(method, payload).await.unwrap_err()),
            "TerminalSessionLookupError"
        );
    }
    // Resizing or closing what does not exist is not an error.
    rpc.ok(
        "terminal.resize",
        with(target("nope"), json!({"cols": 80, "rows": 24})),
    )
    .await;
    rpc.ok("terminal.close", target("nope")).await;

    // Observing needs an existing terminal; attaching without a cwd cannot create one.
    for method in ["terminal.observe", "terminal.attach"] {
        let stream = rpc.subscribe(method, target("nope")).await;
        let exit = rpc.exit(stream).await;
        assert_eq!(tag(&exit), "TerminalSessionLookupError");
    }

    // A payload that does not decode is a defect.
    let invalid = rpc
        .call(
            "terminal.open",
            with(open_payload("term-1", &cwd), json!({"cols": 0})),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid["cause"][0]["_tag"], "Die");

    // The expected pid guards writes to a process that is gone.
    rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    let stale = rpc
        .call(
            "terminal.write",
            with(target("term-1"), json!({"data": "x", "expectedPid": 1})),
        )
        .await
        .unwrap_err();
    assert_eq!(tag(&stale), "TerminalProcessChangedError");
}

#[tokio::test]
async fn resume_keeps_a_closed_terminal_closed() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();
    rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    rpc.ok("terminal.close", target("term-1")).await;

    let resumed = rpc
        .subscribe(
            "terminal.attach",
            with(target("term-1"), json!({"resume": true, "cwd": cwd})),
        )
        .await;
    let event = rpc.next(resumed).await;
    assert_eq!(
        event,
        json!({"type": "closed", "threadId": THREAD, "terminalId": "term-1"})
    );

    // Without `resume` the same attach starts it again.
    let fresh = rpc
        .subscribe(
            "terminal.attach",
            with(open_payload("term-1", &cwd), json!({"cwd": cwd})),
        )
        .await;
    assert_eq!(rpc.next(fresh).await["snapshot"]["status"], "running");
}

#[tokio::test]
async fn metadata_follows_the_terminals() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();
    rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;

    let meta = rpc.subscribe("subscribeTerminalMetadata", json!({})).await;
    let snapshot = rpc.next(meta).await;
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["terminals"][0]["terminalId"], "term-1");
    assert_eq!(snapshot["terminals"][0]["hasRunningSubprocess"], false);
    assert!(snapshot["managerId"].is_string());
    let validator = ws_schema_validator("TerminalMetadataStreamEvent");
    assert!(validator.is_valid(&snapshot), "{snapshot}");

    rpc.ok("terminal.open", open_payload("term-2", &cwd)).await;
    let upsert = rpc.next_matching(meta, |e| e["type"] == "upsert").await;
    assert_eq!(upsert["terminal"]["terminalId"], "term-2");
    assert_eq!(upsert["terminal"]["label"], "Terminal 2");
    assert!(validator.is_valid(&upsert));

    // Closing a whole thread removes each terminal.
    rpc.ok("terminal.close", json!({"threadId": THREAD})).await;
    let mut removed = Vec::new();
    while removed.len() < 2 {
        let event = rpc.next_matching(meta, |e| e["type"] == "remove").await;
        assert!(validator.is_valid(&event));
        removed.push(event["terminalId"].as_str().unwrap().to_owned());
    }
    removed.sort();
    assert_eq!(removed, ["term-1", "term-2"]);
}

#[tokio::test]
async fn terminal_scopes_are_enforced() {
    let harness = Harness::start().await;
    let (_dir, cwd) = cwd();
    let code = harness.pair(Some(vec![AuthScope::TerminalRead]));
    let token = harness.exchange(&code).await;
    let ticket = harness.ticket(&token).await;
    let mut reader = Rpc::new(harness.connect(&ticket, "").await);

    // Reading is allowed: the metadata stream answers.
    let meta = reader
        .subscribe("subscribeTerminalMetadata", json!({}))
        .await;
    assert_eq!(reader.next(meta).await["type"], "snapshot");
    // Operating is not.
    for (method, payload) in [
        ("terminal.open", open_payload("term-1", &cwd)),
        (
            "terminal.write",
            with(target("term-1"), json!({"data": "x"})),
        ),
        (
            "terminal.resize",
            with(target("term-1"), json!({"cols": 80, "rows": 24})),
        ),
        ("terminal.clear", target("term-1")),
        ("terminal.close", target("term-1")),
    ] {
        let denied = reader.call(method, payload).await.unwrap_err();
        assert_eq!(
            denied["cause"][0]["error"]["_tag"], "EnvironmentAuthorizationError",
            "{method}"
        );
        assert_eq!(
            denied["cause"][0]["error"]["requiredScope"],
            "terminal:operate"
        );
    }
    let attach = reader.subscribe("terminal.attach", target("term-1")).await;
    let exit = reader.exit(attach).await;
    assert_eq!(
        exit["cause"][0]["error"]["_tag"],
        "EnvironmentAuthorizationError"
    );

    // An operator can attach and a reader can observe it.
    let mut operator = harness.rpc().await;
    operator
        .ok("terminal.open", open_payload("term-1", &cwd))
        .await;
    let observed = reader.subscribe("terminal.observe", target("term-1")).await;
    assert_eq!(reader.next(observed).await["snapshot"]["status"], "running");
}

#[tokio::test]
async fn viewers_share_the_smallest_grid_and_it_grows_back_when_one_leaves() {
    let harness = Harness::start().await;
    let (_dir, cwd) = cwd();
    let mut phone = harness.rpc().await;
    let mut desktop = harness.rpc().await;
    phone
        .ok("terminal.open", open_payload("term-1", &cwd))
        .await;

    let small = phone
        .subscribe(
            "terminal.attach",
            with(target("term-1"), json!({"cols": 50, "rows": 20})),
        )
        .await;
    assert_eq!(phone.next(small).await["snapshot"]["cols"], 50);
    let big = desktop
        .subscribe(
            "terminal.attach",
            with(target("term-1"), json!({"cols": 150, "rows": 40})),
        )
        .await;
    // The terminal keeps the phone's size; the desktop draws that grid.
    let snapshot = desktop.next(big).await;
    assert_eq!(snapshot["snapshot"]["cols"], 50);
    assert_eq!(snapshot["snapshot"]["rows"], 20);
    // A viewer's own resize cannot grow the terminal past the smaller one.
    desktop
        .ok(
            "terminal.resize",
            with(target("term-1"), json!({"cols": 200, "rows": 60})),
        )
        .await;
    let observed = desktop
        .subscribe("terminal.observe", target("term-1"))
        .await;
    assert_eq!(desktop.next(observed).await["snapshot"]["cols"], 50);

    // When the phone detaches the desktop's size applies.
    phone.interrupt(small).await;
    let grown = desktop
        .next_matching(big, |e| e["type"] == "activity")
        .await;
    assert_eq!(grown["cols"], 200);
}

#[tokio::test]
async fn stopping_the_server_hangs_up_its_shells() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();
    let snapshot = rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    let pid = snapshot["pid"].as_u64().unwrap();
    assert!(alive(pid));
    drop(rpc);
    harness.server.shutdown().await;
    wait_gone(pid).await;
}

/// Same keys and JSON types, recursively; values are free. Arrays are compared element by element
/// against the oracle's first element.
fn assert_same_shape(ours: &Value, oracle: &Value, path: &str) {
    match (ours, oracle) {
        (Value::Object(a), Value::Object(b)) => {
            let mut left: Vec<_> = a.keys().collect();
            let mut right: Vec<_> = b.keys().collect();
            left.sort();
            right.sort();
            assert_eq!(
                left, right,
                "keys differ at {path}: ours {ours}, oracle {oracle}"
            );
            for (key, value) in a {
                assert_same_shape(value, &b[key], &format!("{path}.{key}"));
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if let Some(template) = b.first() {
                for (at, item) in a.iter().enumerate() {
                    assert_same_shape(item, template, &format!("{path}[{at}]"));
                }
            }
        }
        (Value::String(_), Value::String(_))
        | (Value::Number(_), Value::Number(_))
        | (Value::Bool(_), Value::Bool(_))
        | (Value::Null, Value::Null) => {}
        _ => panic!("type differs at {path}: ours {ours}, oracle {oracle}"),
    }
}

#[tokio::test]
async fn frames_have_the_shapes_a_real_t3_server_sends() {
    let oracle = support::fixture("ws/terminal-session.oracle.json");
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();

    let shape = |ours: &Value, name: &str| assert_same_shape(ours, &oracle[name], name);
    shape(
        &rpc.ok("terminal.open", open_payload("term-1", &cwd)).await,
        "open",
    );
    let stream = rpc
        .subscribe(
            "terminal.attach",
            with(target("term-1"), json!({"cols": 100, "rows": 30})),
        )
        .await;
    shape(&rpc.next(stream).await, "attachSnapshot");
    rpc.ok(
        "terminal.write",
        with(target("term-1"), json!({"data": "echo x\n"})),
    )
    .await;
    shape(
        &rpc.next_matching(stream, |e| e["type"] == "output").await,
        "output",
    );
    rpc.ok(
        "terminal.resize",
        with(target("term-1"), json!({"cols": 90, "rows": 20})),
    )
    .await;
    shape(
        &rpc.next_matching(stream, |e| e["type"] == "activity").await,
        "activity",
    );
    rpc.ok("terminal.clear", target("term-1")).await;
    shape(
        &rpc.next_matching(stream, |e| e["type"] == "cleared").await,
        "cleared",
    );
    let observed = rpc.subscribe("terminal.observe", target("term-1")).await;
    shape(&rpc.next(observed).await, "observeSnapshot");

    let meta = rpc.subscribe("subscribeTerminalMetadata", json!({})).await;
    shape(&rpc.next(meta).await, "metadataSnapshot");
    rpc.ok(
        "terminal.write",
        with(target("term-1"), json!({"data": "exit 3\n"})),
    )
    .await;
    shape(
        &rpc.next_matching(stream, |e| e["type"] == "exited").await,
        "exited",
    );
    shape(
        &rpc.next_matching(meta, |e| e["type"] == "upsert").await,
        "metadataUpsert",
    );
    rpc.ok("terminal.close", target("term-1")).await;
    shape(
        &rpc.next_matching(stream, |e| e["type"] == "closed").await,
        "closed",
    );
    shape(
        &rpc.next_matching(meta, |e| e["type"] == "remove").await,
        "metadataRemove",
    );

    let errors = &oracle["errors"];
    let err = |ours: Value, name: &str| assert_same_shape(&ours, &errors[name], name);
    err(
        rpc.call("terminal.write", with(target("nope"), json!({"data": "x"})))
            .await
            .unwrap_err(),
        "sessionLookup",
    );
    err(
        rpc.call("terminal.open", open_payload("t", "/definitely/not/here"))
            .await
            .unwrap_err(),
        "cwdNotFound",
    );
    err(
        rpc.call("terminal.open", open_payload("t", "/etc/hosts"))
            .await
            .unwrap_err(),
        "cwdNotDirectory",
    );
    err(
        rpc.call(
            "terminal.open",
            with(open_payload("t", &cwd), json!({"cols": 0})),
        )
        .await
        .unwrap_err(),
        "invalidPayload",
    );
    let unknown = rpc.subscribe("terminal.observe", target("nope")).await;
    err(rpc.exit(unknown).await, "observeUnknown");
}

#[tokio::test]
async fn a_command_in_the_foreground_shows_as_a_running_subprocess() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let (_dir, cwd) = cwd();
    rpc.ok("terminal.open", open_payload("term-1", &cwd)).await;
    let stream = rpc.subscribe("terminal.attach", target("term-1")).await;
    rpc.next(stream).await;

    rpc.ok(
        "terminal.write",
        with(target("term-1"), json!({"data": "sleep 4\n"})),
    )
    .await;
    let busy = rpc
        .next_matching(stream, |e| {
            e["type"] == "activity" && e["hasRunningSubprocess"] == true
        })
        .await;
    assert_eq!(busy["label"], "sleep");
    assert!(ws_schema_validator("TerminalAttachStreamEvent").is_valid(&busy));
    let idle = rpc
        .next_matching(stream, |e| {
            e["type"] == "activity" && e["hasRunningSubprocess"] == false
        })
        .await;
    assert_eq!(idle["label"], "Terminal 1");
}

#[tokio::test]
async fn a_terminal_in_a_worktree_builds_into_the_shared_build_folder() {
    if std::env::var_os("CARGO_TARGET_DIR").is_some()
        || std::env::var_os("CARGO_BUILD_TARGET_DIR").is_some()
    {
        return;
    }
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let repo = support::init_repo();
    let (_dir, parent) = cwd();
    let worktree = format!("{parent}/wt");
    let git = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-b", "work", &worktree])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(git.status.success(), "{git:?}");

    rpc.ok("terminal.open", open_payload("term-1", &worktree))
        .await;
    let stream = rpc.subscribe("terminal.attach", target("term-1")).await;
    rpc.ok(
        "terminal.write",
        with(
            target("term-1"),
            json!({"data": "printf 'T=%s|\\n' \"$CARGO_TARGET_DIR\"\n"}),
        ),
    )
    .await;
    let expected = format!("T={}/", harness.home.path().join("build").display());
    let items = until_output(&mut rpc, stream, "|\r\n").await;
    let seen: String = items
        .iter()
        .filter_map(|i| i["data"].as_str().or(i["snapshot"]["history"].as_str()))
        .collect();
    assert!(seen.contains(&expected), "{seen:?} lacks {expected:?}");

    // A plain folder's terminal leaves it unset.
    let (_plain, plain) = cwd();
    rpc.ok("terminal.open", open_payload("term-2", &plain))
        .await;
    let stream = rpc.subscribe("terminal.attach", target("term-2")).await;
    rpc.ok(
        "terminal.write",
        with(
            target("term-2"),
            json!({"data": "printf 'T=%s|\\n' \"$CARGO_TARGET_DIR\"\n"}),
        ),
    )
    .await;
    until_output(&mut rpc, stream, "T=|\r\n").await;
}
