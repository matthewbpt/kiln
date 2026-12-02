//! Imports from a REAL T3 server: its live data folder (read through a copy, as for a running
//! install) and its RPCs agree, and both land in our server. Ignored by default: it needs
//! `~/.t3/bin/t3`, the `claude` CLI, a login and network (one Haiku turn, a fraction of a cent).
//!
//! `cargo test -p kiln-server --test oracle_import -- --ignored --nocapture`

mod support;

use std::time::Duration;

use kiln_protocol::ids::ThreadId;
use kiln_server::import::local::LocalInstall;
use serde_json::{Value, json};
use support::oracle::{Oracle, t3_cli};
use support::{Harness, init_repo};

#[tokio::test]
#[ignore = "needs the local t3 install, the claude CLI and network"]
async fn a_real_t3_server_is_imported_from_its_files_and_over_rpc() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut real = oracle.rpc().await;
    let repo = init_repo();
    let root = repo.path().canonicalize().unwrap().display().to_string();
    real.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Real", "workspaceRoot": root}),
    )
    .await;
    let launched = real
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Real thread",
                   "generateTitle": false,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "Reply with exactly the word: ok", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let mut over_rpc = Value::Null;
    for _ in 0..240 {
        let p = real
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if p["runs"][0]["status"] == "completed" {
            over_rpc = p;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(over_rpc.is_object(), "the turn never completed");

    // The server is still running: this is the live-install case.
    let local = LocalInstall::open(oracle.base_dir()).unwrap();
    let catalog = local.catalog().unwrap();
    assert_eq!(catalog.projects.len(), 1);
    assert_eq!(catalog.projects[0].threads.len(), 1);
    let from_files = serde_json::to_value(local.thread(&ThreadId::new(&thread)).unwrap()).unwrap();
    for key in ["thread", "runs", "messages", "nodes", "providerThreads"] {
        assert_eq!(from_files[key], over_rpc[key], "{key}");
    }
    // The RPC leaves a tool's output out (`outputOmitted`; `orchestration.getTurnItem` has it);
    // the database has it whole. Otherwise the two agree.
    let without_output = |items: &Value| -> Vec<Value> {
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let mut item = item.clone();
                let object = item.as_object_mut().unwrap();
                object.remove("output");
                object.remove("outputOmitted");
                item
            })
            .collect()
    };
    assert_eq!(
        without_output(&from_files["turnItems"]),
        without_output(&over_rpc["turnItems"])
    );
    let omitted: Vec<&Value> = over_rpc["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["outputOmitted"] == true)
        .collect();
    assert!(!omitted.is_empty(), "the real server omits tool output");
    let full = real
        .ok(
            "orchestration.getTurnItem",
            json!({"threadId": thread, "itemId": omitted[0]["id"]}),
        )
        .await;
    // `IMPORT_FIXTURE_OUT=<file>` keeps what was read, for the offline import tests.
    if let Some(out) = std::env::var_os("IMPORT_FIXTURE_OUT") {
        let fixture = json!({
            "_about": "A thread of a real T3 0.1.13 server (one Haiku turn), read two ways: `fromFiles` is its data folder's projection tables (whole tool outputs); `overRpc` is orchestration.getThreadProjection (tool output left out, `outputOmitted`); `turnItem` is getTurnItem for an omitted one. Captured by crates/kiln-server/tests/oracle_import.rs.",
            "project": {"id": "project-1", "title": "Real", "workspaceRoot": root},
            "fromFiles": from_files, "overRpc": over_rpc, "turnItem": full,
        });
        std::fs::write(out, serde_json::to_string_pretty(&fixture).unwrap()).unwrap();
    }

    // And both feed our server.
    let ours = Harness::start().await;
    let mut rpc = ours.rpc().await;
    support::import::create_project(&mut rpc, "project-1", repo.path()).await;
    let result = rpc
        .ok(
            "import.applyThread",
            json!({"sourceId": catalog.source_id, "projection": from_files,
                   "targetProjectId": "project-1", "pathMap": [], "sameMachine": false}),
        )
        .await;
    assert_eq!(result["outcome"], "imported");
    let imported = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert_eq!(imported["messages"], over_rpc["messages"]);
    assert_eq!(imported["turnItems"], from_files["turnItems"]);
}
