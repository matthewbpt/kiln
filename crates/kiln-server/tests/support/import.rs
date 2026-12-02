//! Fixtures for the import tests: threads read from a source server, and a T3-shaped install on
//! disk built from them.

use kiln_providers::events::TurnStatus;
use serde_json::{Value, json};

use super::fake_provider::*;
use super::rpc::Rpc;
use super::{Harness, init_repo};

pub async fn create_project(rpc: &mut Rpc, id: &str, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": format!("cmd-{id}"), "projectId": id,
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

/// A source server with one finished turn; its projection, as `getThreadProjection` returns it.
pub async fn finished_thread() -> Value {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    fake.script(|ctx| {
        vec![
            turn_running(ctx),
            assistant(ctx, "a1", "Hello there", false),
            terminal(ctx, TurnStatus::Completed),
        ]
    });
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Greeting",
                "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "say hello", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if projection["runs"][0]["status"] == "completed" {
            return projection;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the source turn never completed");
}

/// A source thread caught mid-turn.
pub async fn running_thread() -> Value {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    fake.script(|ctx| hold_at(ctx, "gate", "partial"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Busy",
                "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "work", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        let busy = projection["turnItems"]
            .as_array()
            .is_some_and(|items| items.iter().any(|i| i["status"] == "running"));
        if projection["runs"][0]["status"] == "running" && busy {
            fake.release("gate");
            return projection;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the source turn never started");
}

/// The projection key and table of each entity a T3 install stores per thread.
pub const ENTITY_TABLES: &[(&str, &str)] = &[
    ("runs", "orchestration_v2_projection_runs"),
    ("attempts", "orchestration_v2_projection_run_attempts"),
    ("nodes", "orchestration_v2_projection_nodes"),
    ("subagents", "orchestration_v2_projection_subagents"),
    (
        "providerSessions",
        "orchestration_v2_projection_provider_sessions",
    ),
    (
        "providerThreads",
        "orchestration_v2_projection_provider_threads",
    ),
    (
        "providerTurns",
        "orchestration_v2_projection_provider_turns",
    ),
    (
        "runtimeRequests",
        "orchestration_v2_projection_runtime_requests",
    ),
    ("messages", "orchestration_v2_projection_messages"),
    ("plans", "orchestration_v2_projection_plans"),
    ("turnItems", "orchestration_v2_projection_turn_items"),
    (
        "checkpointScopes",
        "orchestration_v2_projection_checkpoint_scopes",
    ),
    ("checkpoints", "orchestration_v2_projection_checkpoints"),
    (
        "contextHandoffs",
        "orchestration_v2_projection_context_handoffs",
    ),
    (
        "contextTransfers",
        "orchestration_v2_projection_context_transfers",
    ),
];

/// A T3 data folder holding `projections` (each under its project), with the columns this
/// importer reads. `oracle_import.rs` checks the same reads against a real server's database.
pub fn t3_install(project: &Value, projections: &[Value]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("statev2.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_projects (project_id TEXT, title TEXT, workspace_root TEXT,
            created_at TEXT, deleted_at TEXT);
         CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT, project_id TEXT,
            title TEXT, updated_at TEXT, archived_at TEXT, deleted_at TEXT, payload_json TEXT);",
    )
    .unwrap();
    for (_, table) in ENTITY_TABLES {
        conn.execute_batch(&format!(
            "CREATE TABLE {table} (thread_id TEXT, target_thread_id TEXT, ordinal INTEGER,
                created_at TEXT, payload_json TEXT);"
        ))
        .unwrap();
    }
    conn.execute(
        "INSERT INTO projection_projects VALUES (?1, ?2, ?3, '2026-01-01T00:00:00.000Z', NULL)",
        rusqlite::params![
            project["id"].as_str().unwrap(),
            project["title"].as_str().unwrap(),
            project["workspaceRoot"].as_str().unwrap(),
        ],
    )
    .unwrap();
    for projection in projections {
        let thread = &projection["thread"];
        let id = thread["id"].as_str().unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)",
            rusqlite::params![
                id,
                thread["projectId"].as_str().unwrap(),
                thread["title"].as_str().unwrap(),
                thread["updatedAt"].as_str().unwrap(),
                thread["archivedAt"].as_str(),
                thread.to_string(),
            ],
        )
        .unwrap();
        for (key, table) in ENTITY_TABLES {
            for entity in projection[key].as_array().unwrap() {
                conn.execute(
                    &format!("INSERT INTO {table} VALUES (?1, ?1, ?2, ?3, ?4)"),
                    rusqlite::params![
                        id,
                        entity["ordinal"].as_i64().unwrap_or(0),
                        entity["createdAt"].as_str().unwrap_or("0"),
                        entity.to_string(),
                    ],
                )
                .unwrap();
            }
        }
    }
    drop(conn);
    std::fs::write(dir.path().join("environment-id"), "env-from-install\n").unwrap();
    dir
}

pub async fn project_shell(rpc: &mut Rpc, id: &str) -> Value {
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let first = rpc.next(shell).await;
    first["snapshot"]["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .cloned()
        .unwrap()
}
