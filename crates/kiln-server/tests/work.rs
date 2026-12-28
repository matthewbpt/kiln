//! What the control socket says a stop would cut off.

mod support;

use std::time::Duration;

use kiln_server::control::{self, Reply, Request, Work};
use serde_json::{Value, json};
use support::claude_cli::ClaudeCli;
use support::fake_provider::*;
use support::{Harness, Rpc, init_repo};

async fn work(harness: &Harness) -> Work {
    match control::request(harness.home.path(), &Request::Work).await {
        Ok(Reply::Work(work)) => work,
        other => panic!("{other:?}"),
    }
}

/// Asks until the answer is `expected`.
async fn becomes(harness: &Harness, expected: Work) {
    let mut last = None;
    for _ in 0..200 {
        let now = work(harness).await;
        if now == expected {
            return;
        }
        last = Some(now);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{last:?}, not {expected:?}");
}

async fn project(rpc: &mut Rpc, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

fn launch(command_id: &str, text: &str) -> Value {
    json!({
        "commandId": command_id, "projectId": "project-1", "title": "New thread",
        "generateTitle": false,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
        "initialMessage": {"text": text, "attachments": []},
    })
}

#[tokio::test]
async fn a_running_turn_and_one_that_waits_for_an_answer_are_work_until_they_end() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    assert!(work(&harness).await.is_empty());

    fake.script(|ctx| hold_at(ctx, "go", "done"));
    rpc.ok("orchestration.launchThread", launch("c-1", "one"))
        .await;
    let turn = Work {
        turns: 1,
        ..Work::default()
    };
    becomes(&harness, turn.clone()).await;

    fake.script(|ctx| approval_then_reply(ctx, "request-1", "done"));
    rpc.ok("orchestration.launchThread", launch("c-2", "two"))
        .await;
    becomes(&harness, Work { waiting: 1, ..turn }).await;

    fake.release("go");
    becomes(
        &harness,
        Work {
            waiting: 1,
            ..Work::default()
        },
    )
    .await;
}

#[tokio::test]
async fn a_command_in_a_terminal_is_work_and_an_idle_shell_is_not() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let folder = tempfile::tempdir().unwrap();
    let terminal = json!({"threadId": "thread-1", "terminalId": "term-1"});
    let mut open = terminal.clone();
    open["cwd"] = json!(folder.path());
    rpc.ok("terminal.open", open).await;
    assert!(work(&harness).await.is_empty());

    let mut write = terminal.clone();
    write["data"] = json!("sleep 60\n");
    rpc.ok("terminal.write", write).await;

    becomes(
        &harness,
        Work {
            commands: vec!["sleep".into()],
            ..Work::default()
        },
    )
    .await;
}

/// Even at its prompt: text that was not sent would be lost.
#[tokio::test]
async fn an_open_cli_of_a_terminal_thread_is_work() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    cli.create(&mut rpc, "c", json!({})).await;
    let launch = cli.launch(1).await;

    becomes(
        &cli.harness,
        Work {
            agents: 1,
            ..Work::default()
        },
    )
    .await;

    launch.tell("exit 0");
    becomes(&cli.harness, Work::default()).await;
}
