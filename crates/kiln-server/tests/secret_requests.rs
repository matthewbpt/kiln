//! `request_secret`: an agent asks for a secret, the thread shows a private card, a client
//! answers it through `secrets.answerRequest`, and the agent gets an owner-only file or a
//! one-use ref. The value never enters the thread.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::rpc::Rpc;
use support::{Harness, init_repo};

async fn until(mut ready: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out");
}

/// A thread whose turn stays running (gated), and its agent's MCP client.
async fn running_thread(fake: &FakeProvider, rpc: &mut Rpc, root: &str) -> (String, Mcp) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root}),
    )
    .await;
    fake.script(|ctx| {
        vec![
            turn_running(ctx),
            Step::Gate("finish".into()),
            terminal(ctx, kiln_providers::events::TurnStatus::Completed),
        ]
    });
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Needs a token",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "push the branch", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.turns().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    (
        thread,
        Mcp::connect(&config.endpoint, &config.authorization_header).await,
    )
}

/// The thread's secret cards, as `(id, status, secretStatus)`, once there are `count`.
async fn cards(rpc: &mut Rpc, thread: &str, count: usize) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for _ in 0..200 {
        let projection = projection(rpc, thread).await;
        found = projection["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "secret_request")
            .map(|item| {
                (
                    item["id"].as_str().unwrap().to_owned(),
                    item["status"].as_str().unwrap().to_owned(),
                    item["secretStatus"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        if found.len() >= count {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no card: {found:?}");
}

async fn projection(rpc: &mut Rpc, thread: &str) -> Value {
    rpc.ok(
        "orchestration.getThreadProjection",
        json!({"threadId": thread}),
    )
    .await
}

#[tokio::test]
async fn a_saved_secret_reaches_the_agent_as_an_owner_only_file_and_never_the_thread() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let (thread, mut mcp) =
        running_thread(&fake, &mut rpc, &repo.path().display().to_string()).await;

    let asked = tokio::spawn(async move {
        mcp.tool(
            "request_secret",
            json!({"label": "GitHub token", "reason": "To push the branch",
                   "delivery": "file", "clientRequestId": "push-1"}),
        )
        .await
    });
    let card = cards(&mut rpc, &thread, 1).await.remove(0);
    assert_eq!(card.1, "waiting");
    assert_eq!(card.2, "pending");

    rpc.ok(
        "secrets.answerRequest",
        json!({"threadId": thread, "turnItemId": card.0,
               "answer": {"type": "save", "secret": "ghp_hunter2"}}),
    )
    .await;
    let answer = asked.await.unwrap().unwrap();
    assert_eq!(answer["status"], "saved");
    let file = answer["file"].as_str().unwrap();
    assert_eq!(std::fs::read_to_string(file).unwrap(), "ghp_hunter2");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let after = projection(&mut rpc, &thread).await;
    assert!(
        !after.to_string().contains("ghp_hunter2"),
        "the value is not in the thread"
    );
    assert_eq!(cards(&mut rpc, &thread, 1).await[0].2, "saved");

    // An answered card cannot be answered again.
    let again = rpc
        .call(
            "secrets.answerRequest",
            json!({"threadId": thread, "turnItemId": card.0,
                   "answer": {"type": "save", "secret": "other"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        again["cause"][0]["error"],
        json!({"_tag": "SecretRequestError", "reason": "already_answered"}),
        "{again}"
    );
    fake.release("finish");
}

#[tokio::test]
async fn a_declined_card_tells_the_agent_not_to_ask_again() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let (thread, mut mcp) =
        running_thread(&fake, &mut rpc, &repo.path().display().to_string()).await;

    let asked = tokio::spawn(async move {
        mcp.tool(
            "request_secret",
            json!({"label": "API key", "reason": "To call the API"}),
        )
        .await
    });
    let card = cards(&mut rpc, &thread, 1).await.remove(0);
    rpc.ok(
        "secrets.answerRequest",
        json!({"threadId": thread, "turnItemId": card.0, "answer": {"type": "decline"}}),
    )
    .await;
    let answer = asked.await.unwrap().unwrap();
    assert_eq!(
        answer,
        json!({"status": "declined", "note": "The user declined. Don't ask for it in chat or another way; say what's blocked and go on without it."})
    );
    assert_eq!(cards(&mut rpc, &thread, 1).await[0].1, "cancelled");
    fake.release("finish");
}

#[tokio::test]
async fn a_saved_secret_without_file_delivery_is_a_one_use_ref() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let (thread, mut mcp) =
        running_thread(&fake, &mut rpc, &repo.path().display().to_string()).await;
    let asked = tokio::spawn(async move {
        mcp.tool(
            "request_secret",
            json!({"label": "API key", "reason": "To call the API"}),
        )
        .await
    });
    let card = cards(&mut rpc, &thread, 1).await.remove(0);
    rpc.ok(
        "secrets.answerRequest",
        json!({"threadId": thread, "turnItemId": card.0,
               "answer": {"type": "save", "secret": "sk-123"}}),
    )
    .await;
    let answer = asked.await.unwrap().unwrap();
    let reference = answer["secretRef"].as_str().unwrap();
    assert!(
        reference.starts_with("secret-ref:") && reference.len() == "secret-ref:".len() + 32,
        "{reference}"
    );
    assert!(!answer.to_string().contains("sk-123"));
    fake.release("finish");
}

#[tokio::test]
async fn a_client_cannot_record_a_secret_card_itself() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let refused = rpc
        .call(
            "orchestration.dispatchCommand",
            json!({"type": "secret_request.record", "commandId": "c", "threadId": "t",
                   "runId": "r", "nodeId": "n", "turnItemId": "i", "label": "x", "reason": "y",
                   "secretStatus": "saved"}),
        )
        .await;
    assert!(refused.is_err(), "{refused:?}");
}
