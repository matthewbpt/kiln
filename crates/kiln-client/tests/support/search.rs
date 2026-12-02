//! One scenario for `orchestration.searchThreads`, run against the real T3 server (to capture its
//! answers) and against ours (to compare them).
#![allow(dead_code)]

use kiln_client::environment::EnvironmentClient;
use serde_json::{Value, json};

/// Creates a project with three threads whose first messages are the searched text. A model that
/// no provider has makes every run fail at once, so only the user messages exist.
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
            // Search reads the settled projection; give the failed run time to land.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
    }
    json!({"projectId": project_id})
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
