//! Captures what a REAL T3 server emits when a thread changes provider: `provider.switch` on an
//! idle thread, then a run on Claude followed by a message to Codex. Ignored by default: it needs
//! `~/.t3/bin/t3`, the `claude` and `codex` CLIs, their logins and network (a few cents).
//!
//! `cargo test -p kiln-server --test provider_switch_oracle -- --ignored --nocapture`
//!
//! Prints `label: json` lines; the interesting ones are copied to
//! `docs/reference/fixtures/ws/oracle/provider-switch.json`.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::init_repo;
use support::oracle::{Oracle, t3_cli};

#[tokio::test]
#[ignore = "needs the local t3 install, the claude and codex CLIs and network"]
async fn capture_provider_switch_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let repo = init_repo();
    let root = repo.path().canonicalize().unwrap().display().to_string();
    let show = |label: &str, value: &Value| println!("{label}: {value}");

    let config = rpc.ok("server.getConfig", json!({})).await;
    let provider = config["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["instanceId"] == "codex")
        .cloned()
        .unwrap_or_default();
    // An instance that is not ready lists no models; the switch itself does not check them.
    let model = provider["models"][0]["slug"].as_str().unwrap_or("gpt-5.4");
    println!(
        "codex: {} {model} {}",
        provider["status"], provider["message"]
    );
    let claude = json!({"instanceId": "claudeAgent", "model": "haiku"});
    let codex = json!({"instanceId": "codex", "model": model});

    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Live", "workspaceRoot": root}),
    )
    .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.create", "createdBy": "user", "creationSource": "web",
               "commandId": "c", "threadId": "t-1", "projectId": "project-1", "title": "Switch",
               "modelSelection": codex, "runtimeMode": "full-access",
               "interactionMode": "default", "branch": null, "worktreePath": null}),
    )
    .await;
    let events = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": "t-1"}))
        .await;
    rpc.collect(events, Duration::from_secs(1)).await;
    let switched = rpc
        .call(
            "orchestration.dispatchCommand",
            json!({"type": "provider.switch", "commandId": "s", "threadId": "t-1",
                   "modelSelection": claude}),
        )
        .await;
    show("switch", &json!(switched));
    for frame in rpc.collect(events, Duration::from_secs(1)).await {
        show("switch-event", &frame);
    }

    for (id, selection) in [("m1", &claude), ("m2", &codex)] {
        let sent = rpc
            .call(
                "orchestration.dispatchCommand",
                json!({"type": "message.dispatch", "commandId": id, "createdBy": "user",
                       "creationSource": "web", "threadId": "t-1", "messageId": id,
                       "text": "Reply with the single word: ok", "attachments": [],
                       "modelSelection": selection,
                       "dispatchMode": {"type": "start_immediately"}}),
            )
            .await;
        show(&format!("{id}-dispatch"), &json!(sent));
        // Short windows: a quiet socket fails the reader after a few seconds.
        for _ in 0..6 {
            for frame in rpc.collect(events, Duration::from_secs(3)).await {
                show(&format!("{id}-event"), &frame);
            }
        }
    }
}
