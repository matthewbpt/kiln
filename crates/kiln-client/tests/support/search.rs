//! One scenario for `orchestration.searchThreads`, run against the real T3 server (to capture its
//! answers) and against ours (to compare them).
#![allow(dead_code)]

use kiln_client::environment::EnvironmentClient;
use serde_json::{Value, json};

/// Creates a project with three threads whose first messages are the searched text. Both servers
/// run with every provider's binary stubbed to `/usr/bin/false`, so each run fails once its session
/// fails to open and only the user messages exist. A real provider would answer the unknown model
/// in the thread, and the searches would count that message too.
pub async fn seed(client: &EnvironmentClient) -> Value {
    let created = client
        .call("projects.createNew", json!({"name": "search compat"}))
        .await
        .expect("projects.createNew");
    let project_id = created["projectId"].as_str().expect("projectId").to_owned();
    let threads = [
        (
            "search-thread-a",
            "Sidebar polish",
            &[
                (
                    "search-msg-a1",
                    "Please fix the sidebar layout, it overflows on small windows.",
                ),
                ("search-msg-a2", "The Café menu is broken too."),
            ][..],
        ),
        (
            "search-thread-b",
            "Release notes",
            &[
                ("search-msg-b1", "fix sidebar"),
                ("search-msg-b2", "Deploy the model to production"),
                ("search-msg-b3", "models are heavy and slow"),
            ][..],
        ),
        (
            "search-thread-c",
            "Unrelated",
            &[("search-msg-c1", "nothing to see here, move along")][..],
        ),
    ];
    let mut n = 0;
    for (thread_id, title, messages) in threads {
        n += 1;
        client
            .call(
                "orchestration.dispatchCommand",
                json!({
                    "type": "thread.create", "commandId": format!("search-cmd-{n}"),
                    "threadId": thread_id, "projectId": project_id, "title": title,
                    "createdBy": "user", "creationSource": "web",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "kiln-client-compat-no-such-model"},
                    "runtimeMode": "approval-required", "interactionMode": "default",
                    "branch": null, "worktreePath": null,
                }),
            )
            .await
            .expect("thread.create");
        for (message_id, text) in messages {
            n += 1;
            client
                .call(
                    "orchestration.dispatchCommand",
                    json!({
                        "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
                        "commandId": format!("search-cmd-{n}"), "threadId": thread_id,
                        "messageId": message_id, "text": text, "attachments": [],
                        "deliveryIntent": "auto", "dispatchMode": {"type": "start_immediately"},
                    }),
                )
                .await
                .expect("message.dispatch");
            wait_until_ended(client, thread_id, message_id).await;
        }
    }
    json!({"projectId": project_id})
}

/// Waits until the run the message started has ended, so the next message, and the searches,
/// meet a thread with nothing going.
async fn wait_until_ended(client: &EnvironmentClient, thread_id: &str, message_id: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let projection = client
            .call(
                "orchestration.getThreadProjection",
                json!({"threadId": thread_id}),
            )
            .await
            .expect("orchestration.getThreadProjection");
        let ended = projection["runs"].as_array().is_some_and(|runs| {
            runs.iter().any(|run| {
                run["userMessageId"] == message_id
                    && matches!(
                        run["status"].as_str(),
                        Some("completed" | "failed" | "interrupted" | "cancelled")
                    )
            })
        });
        if ended {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the run of {message_id} never ended: {:#}",
            projection["runs"]
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// The queries the scenario asks, with the limit when it sets one.
pub const QUERIES: &[(&str, Option<u32>)] = &[
    ("sidebar", None),
    ("fix sidebar", None),
    ("\"fix sidebar\"", None),
    ("cafe", None),
    ("model", None),
    ("models", None),
    ("fts", None),
    ("zzzzz", None),
    ("  sidebar  ", None),
    ("sidebar", Some(1)),
    ("move along", None),
];

/// Each query's result, or its error, exactly as the server answered.
pub async fn answers(client: &EnvironmentClient) -> Vec<Value> {
    let mut out = Vec::new();
    for (query, limit) in QUERIES {
        let mut input = json!({"query": query});
        if let Some(limit) = limit {
            input["limit"] = json!(limit);
        }
        let answer = match client.call("orchestration.searchThreads", input).await {
            Ok(value) => value,
            Err(error) => json!({"error": format!("{error:?}")}),
        };
        out.push(json!({"input": {"query": query, "limit": limit}, "answer": answer}));
    }
    // Inputs the schema refuses, and the extra keys newer clients send.
    let long = "x".repeat(201);
    let probes = [
        json!({"query": "a"}),
        json!({"query": ""}),
        json!({"query": "   "}),
        json!({"query": "sidebar", "limit": 0}),
        json!({"query": "sidebar", "limit": 51}),
        json!({"query": long}),
        json!({"query": "sidebar", "projectIds": ["no-such-project"]}),
        json!({"query": "sidebar", "titlesOnly": true}),
        json!({"query": "sidebar", "environmentLabel": "Local"}),
    ];
    for input in probes {
        let answer = match client
            .call("orchestration.searchThreads", input.clone())
            .await
        {
            Ok(value) => value,
            Err(error) => json!({"error": format!("{error:?}")}),
        };
        let shown = input["query"].as_str().map_or(input.clone(), |q| {
            let mut input = input.clone();
            input["query"] = json!(q.chars().take(12).collect::<String>());
            input
        });
        out.push(json!({"input": shown, "answer": answer}));
    }
    out
}

/// Opens `search-thread-a` from a search and returns the `opens` the thread then carries.
pub async fn open_from_search(client: &EnvironmentClient, query: &str) -> Value {
    let now = "2026-12-02T08:00:00.000Z";
    client
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.visit", "commandId": format!("search-visit-{query}"),
                "threadId": "search-thread-a", "visitedAt": now, "opened": true,
                "searchQuery": query,
            }),
        )
        .await
        .expect("thread.visit");
    let projection = client
        .call(
            "orchestration.getThreadProjection",
            json!({"threadId": "search-thread-a"}),
        )
        .await
        .expect("projection");
    projection["thread"]["opens"].clone()
}
