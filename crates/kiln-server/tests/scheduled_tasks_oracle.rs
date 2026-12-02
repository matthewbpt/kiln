//! Captures the `scheduledTasks.*` frames of a REAL T3 server (ignored by default; needs
//! `~/.t3/bin/t3`). Nothing here starts a provider: tasks are paused or far in the future, and the
//! one `runNow` uses a project whose launch fails before any model is asked.
//!
//! `cargo test -p kiln-server --test scheduled_tasks_oracle -- --ignored --nocapture`
//!
//! Prints one `label: json` line per frame, for `docs/reference/fixtures/ws/oracle/scheduled-tasks.json`.

mod support;

use serde_json::{Value, json};
use support::oracle::{Oracle, t3_cli};

fn task(id: &str, schedule: Value) -> Value {
    json!({
        "id": id, "title": "Check inbox", "prompt": "Look at the inbox.", "enabled": true,
        "schedule": schedule, "projectId": "project-1", "threadId": null,
        "workspaceStrategy": {"type": "root"},
        "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
        "runtimeMode": "full-access", "interactionMode": "default",
    })
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_scheduled_task_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path())
        .unwrap()
        .display()
        .to_string();
    let show = |label: &str, value: &Value| println!("{label}: {value}");

    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root}),
    )
    .await;

    let stream = rpc.subscribe("scheduledTasks.subscribe", json!({})).await;
    show("subscribe-empty", &rpc.next(stream).await);

    show(
        "upsert-interval",
        &json!(
            rpc.call(
                "scheduledTasks.upsert",
                task("t-interval", json!({"type": "interval", "everyMs": 900000}))
            )
            .await
        ),
    );
    show("subscribe-after-interval", &rpc.next(stream).await);
    show(
        "upsert-fixed",
        &json!(
            rpc.call(
                "scheduledTasks.upsert",
                task(
                    "t-fixed",
                    json!({"type": "fixed_time", "timeOfDay": "9:05", "weekdays": [1, 3]})
                )
            )
            .await
        ),
    );
    show(
        "upsert-once",
        &json!(
            rpc.call(
                "scheduledTasks.upsert",
                task(
                    "t-once",
                    json!({"type": "once", "runAt": "2099-01-01T12:00:00+01:00"})
                )
            )
            .await
        ),
    );
    show(
        "upsert-once-past",
        &json!(
            rpc.call(
                "scheduledTasks.upsert",
                task(
                    "t-past",
                    json!({"type": "once", "runAt": "2001-01-01T12:00:00Z"})
                )
            )
            .await
        ),
    );
    show(
        "upsert-interval-too-short",
        &json!(
            rpc.call(
                "scheduledTasks.upsert",
                task("t-short", json!({"type": "interval", "everyMs": 1000}))
            )
            .await
        ),
    );
    show(
        "upsert-webhook",
        &json!(
            rpc.call(
                "scheduledTasks.upsert",
                task("t-hook", json!({"type": "webhook"}))
            )
            .await
        ),
    );
    let mut continuing = task(
        "t-continue",
        json!({"type": "interval", "everyMs": 3600000}),
    );
    continuing["threadMode"] = json!("fresh_session");
    show(
        "upsert-fresh-session",
        &json!(rpc.call("scheduledTasks.upsert", continuing).await),
    );
    let mut by_command = task("ignored", json!({"type": "interval", "everyMs": 3600000}));
    by_command.as_object_mut().unwrap().remove("id");
    by_command["commandId"] = json!("cmd-1");
    show(
        "upsert-by-command-id",
        &json!(rpc.call("scheduledTasks.upsert", by_command).await),
    );
    let mut missing_project = task(
        "t-noproject",
        json!({"type": "interval", "everyMs": 3600000}),
    );
    missing_project["projectId"] = json!("nope");
    show(
        "upsert-unknown-project",
        &json!(rpc.call("scheduledTasks.upsert", missing_project).await),
    );
    let mut worktree = task(
        "t-worktree",
        json!({"type": "interval", "everyMs": 3600000}),
    );
    worktree["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    show(
        "upsert-worktree-on-non-git",
        &json!(rpc.call("scheduledTasks.upsert", worktree).await),
    );

    // The project does not exist, so the run fails at launch, before any model is asked.
    show(
        "run-now-unknown-project",
        &json!(
            rpc.call("scheduledTasks.runNow", json!({"id": "t-noproject"}))
                .await
        ),
    );
    show(
        "run-now-again",
        &json!(
            rpc.call("scheduledTasks.runNow", json!({"id": "t-noproject"}))
                .await
        ),
    );
    show(
        "pause",
        &json!(
            rpc.call(
                "scheduledTasks.setEnabled",
                json!({"id": "t-interval", "enabled": false})
            )
            .await
        ),
    );
    show(
        "resume",
        &json!(
            rpc.call(
                "scheduledTasks.setEnabled",
                json!({"id": "t-interval", "enabled": true})
            )
            .await
        ),
    );
    show(
        "set-enabled-unknown",
        &json!(
            rpc.call(
                "scheduledTasks.setEnabled",
                json!({"id": "nope", "enabled": true})
            )
            .await
        ),
    );
    show(
        "rotate",
        &json!(
            rpc.call("scheduledTasks.rotateWebhookToken", json!({"id": "t-hook"}))
                .await
        ),
    );
    show(
        "rotate-not-webhook",
        &json!(
            rpc.call(
                "scheduledTasks.rotateWebhookToken",
                json!({"id": "t-interval"})
            )
            .await
        ),
    );
    show(
        "run-now-webhook",
        &json!(
            rpc.call("scheduledTasks.runNow", json!({"id": "t-hook"}))
                .await
        ),
    );
    show(
        "run-now-unknown",
        &json!(
            rpc.call("scheduledTasks.runNow", json!({"id": "nope"}))
                .await
        ),
    );
    show(
        "deliveries",
        &json!(
            rpc.call(
                "scheduledTasks.listWebhookDeliveries",
                json!({"id": "t-hook", "acceptAnyOutcome": true})
            )
            .await
        ),
    );
    show(
        "delivery-unknown",
        &json!(
            rpc.call(
                "scheduledTasks.getWebhookDelivery",
                json!({"id": "t-hook", "deliveryId": "x"})
            )
            .await
        ),
    );

    let final_list = {
        let again = rpc.subscribe("scheduledTasks.subscribe", json!({})).await;
        rpc.next(again).await
    };
    show("subscribe-final", &final_list);
    show(
        "delete",
        &json!(
            rpc.call("scheduledTasks.delete", json!({"id": "t-interval"}))
                .await
        ),
    );
    show(
        "delete-unknown",
        &json!(
            rpc.call("scheduledTasks.delete", json!({"id": "nope"}))
                .await
        ),
    );
}
