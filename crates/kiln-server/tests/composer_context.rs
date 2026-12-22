//! Messages that carry composer context (`[label](t3-context://…)` plus `context.records`):
//! the provider is shown the projection on start, queued start and steer, while the stored
//! message keeps the text and context as the client sent them.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

const LINK: &str = "[Build lines 12-14](t3-context://v1/terminal/terminal_abc)";

fn context() -> Value {
    json!({"version": 1, "records": [{
        "version": 1, "kind": "terminal", "contextId": "terminal_abc",
        "label": "Build lines 12-14", "terminalId": "default", "terminalLabel": "Build",
        "lineStart": 12, "lineEnd": 14, "text": "error: one\nerror: two\nerror: three",
    }]})
}

fn projected(text: &str) -> String {
    format!(
        "{}\n\n<t3_context version=\"1\">\n<context kind=\"terminal\" id=\"terminal_abc\">\nterminal: Build\n12 | error: one\n13 | error: two\n14 | error: three\n</context>\n</t3_context>",
        text.replace(LINK, "[Terminal: Build lines 12-14; ref=terminal_abc]")
    )
}

fn send(thread: &str, command: &str, text: &str, mode: Value) -> Value {
    json!({
        "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
        "commandId": command, "threadId": thread, "messageId": format!("m-{command}"),
        "text": text, "context": context(), "attachments": [], "dispatchMode": mode,
    })
}

async fn wait_for(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&projection) {
            return projection;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state");
}

#[tokio::test]
async fn the_provider_reads_the_projection_on_start_queue_and_steer_while_clients_keep_the_wire_form()
 {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({
            "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
            "commandId": "c-1", "threadId": "t-1", "projectId": "project-1", "title": "Empty",
            "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null,
        }),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "go", "done"));
    let start_text = format!("why did {LINK} fail?");
    rpc.ok(
        "orchestration.dispatchCommand",
        send(
            "t-1",
            "c-2",
            &start_text,
            json!({"type": "start_immediately"}),
        ),
    )
    .await;
    let running = wait_for(&mut rpc, "t-1", |p| p["runs"][0]["status"] == "running").await;
    let run = running["runs"][0]["id"].clone();
    assert_eq!(fake.turns()[0].text, projected(&start_text));

    let steer_text = format!("and {LINK} again");
    rpc.ok(
        "orchestration.dispatchCommand",
        send(
            "t-1",
            "c-3",
            &steer_text,
            json!({"type": "steer_active", "targetRunId": run}),
        ),
    )
    .await;
    for _ in 0..100 {
        if !fake.steers().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fake.steers()[0].1, projected(&steer_text));

    let queued_text = format!("then {LINK}");
    rpc.ok(
        "orchestration.dispatchCommand",
        send(
            "t-1",
            "c-4",
            &queued_text,
            json!({"type": "queue_after_active"}),
        ),
    )
    .await;
    fake.release("go");
    wait_for(&mut rpc, "t-1", |p| {
        p["runs"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r[1]["status"] == "completed")
    })
    .await;
    assert_eq!(fake.turns()[1].text, projected(&queued_text));

    // Clients still read what they sent.
    let stored = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": "t-1"}),
        )
        .await;
    let messages: Vec<_> = stored["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .collect();
    assert_eq!(messages.len(), 3);
    for (message, text) in messages
        .iter()
        .zip([&start_text, &steer_text, &queued_text])
    {
        assert_eq!(message["text"], json!(text));
        assert_eq!(message["context"], context());
    }
}
