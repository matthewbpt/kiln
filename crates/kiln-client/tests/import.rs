//! The import engine: another environment's threads land in ours, through the client stack, from
//! a real T3 thread captured by `kiln-server`'s `oracle_import` test.

mod support;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use kiln_client::environment::EnvironmentClient;
use kiln_client::import::ImportSource;
use kiln_client::import::engine::{ThreadOutcome, run};
use kiln_client::import::plan::{ProjectTarget, default_plan};
use kiln_client::import::remote::RemoteSource;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::shell::SyncStatus;
use kiln_server::rpc::RpcError;
use serde_json::{Value, json};
use support::{TestServer, registry, wait_for};

fn fixture() -> Value {
    let text = include_str!("../../../docs/reference/fixtures/ws/oracle/import-thread.json");
    serde_json::from_str(text).unwrap()
}

async fn pair(
    registry: &kiln_client::registry::EnvironmentRegistry,
    server: &TestServer,
) -> Arc<EnvironmentClient> {
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    wait_for(client.shell(), |s| s.status == SyncStatus::Live).await;
    client
}

/// A server holding the fixture thread, as if it were the other environment. `stub_rpc` makes
/// it answer the way a real T3 server does: tool output left out of the projection.
async fn source_server(root: &std::path::Path, stub_rpc: bool) -> TestServer {
    let fixture = fixture();
    let over_rpc = fixture["overRpc"].clone();
    let turn_item = fixture["turnItem"].clone();
    let server = TestServer::start_with(move |registry| {
        if stub_rpc {
            registry.register_unary(
                "orchestration.getThreadProjection",
                kiln_protocol::auth::AuthScope::OrchestrationRead,
                move |_, _: Value| {
                    let value = over_rpc.clone();
                    async move { Ok::<Value, RpcError>(value) }
                },
            );
            registry.register_unary(
                "orchestration.getTurnItem",
                kiln_protocol::auth::AuthScope::OrchestrationRead,
                move |_, _: Value| {
                    let value = turn_item.clone();
                    async move { Ok::<Value, RpcError>(value) }
                },
            );
        }
    })
    .await;
    let registry = registry();
    let client = pair(&registry, &server).await;
    client
        .call(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
                   "title": "Real", "workspaceRoot": root.display().to_string()}),
        )
        .await
        .unwrap();
    client
        .call(
            "import.applyThread",
            json!({"sourceId": "seed", "projection": fixture["fromFiles"],
                   "targetProjectId": "project-1", "sameMachine": false}),
        )
        .await
        .unwrap();
    // Keep the pairing alive for the source's lifetime.
    std::mem::forget(registry);
    server
}

#[tokio::test]
async fn a_remote_environment_is_imported_into_ours_and_again_without_duplicates() {
    let folder = tempfile::tempdir().unwrap();
    let source = source_server(folder.path(), true).await;
    let target = TestServer::start().await;
    let registry = registry();
    let source_client = pair(&registry, &source).await;
    let target_client = pair(&registry, &target).await;

    let remote = RemoteSource::new(source_client);
    let catalog = remote.catalog().await.unwrap();
    assert_eq!(catalog.projects.len(), 1);
    assert_eq!(catalog.projects[0].threads.len(), 1);
    assert!(!catalog.same_machine);

    let local = target_client.shell().get();
    let local_projects: Vec<_> = local.projects.values().cloned().collect();
    let plan = default_plan(&catalog, &local_projects, false, &|p| {
        std::path::Path::new(p).is_dir()
    });
    // The folder is on this computer too, so the project is created there.
    assert!(matches!(
        plan.projects[0].target,
        ProjectTarget::Create { .. }
    ));

    let cancel = AtomicBool::new(false);
    let report = run(&plan, &catalog, &remote, &target_client, &cancel, &|_| {}).await;
    assert_eq!(report.projects_created, ["Real"]);
    assert_eq!(report.threads.len(), 1, "{report:?}");
    assert_eq!(
        report.threads[0].outcome,
        ThreadOutcome::Imported,
        "{report:?}"
    );

    // The thread is here, and the tool output the source left out was fetched.
    let thread_id = report.threads[0].thread_id.clone();
    let imported = target_client
        .call(
            "orchestration.getThreadProjection",
            json!({"threadId": thread_id}),
        )
        .await
        .unwrap();
    assert_eq!(imported["messages"], fixture()["fromFiles"]["messages"]);
    let tool = imported["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "command_execution")
        .unwrap();
    assert!(tool["output"].is_string(), "{tool}");
    assert!(tool.get("outputOmitted").is_none(), "{tool}");

    // Importing again changes nothing.
    wait_for(target_client.shell(), |s| {
        s.threads.contains_key(&thread_id)
    })
    .await;
    let again = run(&plan, &catalog, &remote, &target_client, &cancel, &|_| {}).await;
    assert_eq!(again.threads[0].outcome, ThreadOutcome::Skipped);
    assert!(again.projects_created.is_empty());
}

#[tokio::test]
async fn a_project_with_no_folder_here_is_reported_not_imported() {
    let folder = tempfile::tempdir().unwrap();
    let source = source_server(folder.path(), false).await;
    let target = TestServer::start().await;
    let registry = registry();
    let source_client = pair(&registry, &source).await;
    let target_client = pair(&registry, &target).await;
    let remote = RemoteSource::new(source_client);
    let catalog = remote.catalog().await.unwrap();
    // This computer has no such folder.
    let plan = default_plan(&catalog, &[], false, &|_| false);
    assert_eq!(plan.projects[0].target, ProjectTarget::Unmapped);
    let cancel = AtomicBool::new(false);
    let report = run(&plan, &catalog, &remote, &target_client, &cancel, &|_| {}).await;
    assert_eq!(report.projects_failed.len(), 1);
    assert!(report.threads.is_empty());
}
