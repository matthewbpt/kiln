//! Built-in RPC methods: what a client needs to reach "ready" (`docs/reference/protocol.md` §2.9,
//! §3.2), with honest, minimal content.

use std::sync::Arc;

use futures::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use t3_protocol::auth::AuthScope;
use t3_protocol::server_config::{
    ServerConfig, ServerConfigStreamEvent, ServerLifecycleEvent, ServerLifecycleReady,
    ServerLifecycleStreamEvent, ServerLifecycleWelcome, ServerObservability, ServerProbeResult,
    SubscribeServerConfigInput, default_server_settings,
};
use t3_protocol::time::Timestamp;

use crate::ServerState;
use crate::rpc::{Registry, RpcResult};

/// Payload for methods that take "any non-null" (clients send `{}`).
#[derive(Deserialize)]
struct AnyPayload(#[allow(dead_code)] Value);

pub(crate) fn register(registry: &mut Registry, state: Arc<ServerState>) {
    registry.register_unary(
        "server.probe",
        AuthScope::OrchestrationRead,
        |_, _: AnyPayload| async {
            Ok(ServerProbeResult {
                server_time: Some(now()),
            })
        },
    );

    let config_state = state.clone();
    registry.register_stream(
        "subscribeServerConfig",
        AuthScope::OrchestrationRead,
        move |_, _: SubscribeServerConfigInput| {
            // Opt-ins only enable extra event kinds, none of which this server emits yet.
            let snapshot = ServerConfigStreamEvent::snapshot(server_config(&config_state));
            stream::iter([RpcResult::Ok(snapshot)]).chain(stream::pending())
        },
    );

    let lifecycle_state = state;
    registry.register_stream(
        "subscribeServerLifecycle",
        AuthScope::OrchestrationRead,
        move |_, _: AnyPayload| {
            let state = &lifecycle_state;
            let welcome = ServerLifecycleStreamEvent {
                version: 1,
                sequence: 1,
                event: ServerLifecycleEvent::Welcome {
                    payload: ServerLifecycleWelcome {
                        environment: state.descriptor.clone(),
                        cwd: state.cwd.clone(),
                        project_name: project_name(&state.cwd),
                        other: Default::default(),
                    },
                },
            };
            let ready = ServerLifecycleStreamEvent {
                version: 1,
                sequence: 2,
                event: ServerLifecycleEvent::Ready {
                    payload: ServerLifecycleReady {
                        at: Timestamp::from(state.started_at).to_string(),
                        environment: state.descriptor.clone(),
                        update_outcome: None,
                    },
                },
            };
            stream::iter([RpcResult::Ok(welcome), Ok(ready)]).chain(stream::pending())
        },
    );

    register_shell_stub(registry);
}

/// The current time as `DateTimeUtc` text.
fn now() -> String {
    Timestamp::from(chrono::Utc::now()).to_string()
}

fn server_config(state: &ServerState) -> ServerConfig {
    let home = state.home.display();
    ServerConfig {
        environment: state.descriptor.clone(),
        auth: state.auth.clone(),
        cwd: state.cwd.clone(),
        keybindings_config_path: format!("{home}/keybindings.json"),
        keybindings: Vec::new(),
        issues: Vec::new(),
        providers: Vec::new(),
        available_editors: Vec::new(),
        observability: ServerObservability {
            logs_directory_path: format!("{home}/logs"),
            local_tracing_enabled: false,
            otlp_traces_enabled: false,
            otlp_metrics_enabled: false,
            otlp_logs_enabled: false,
        },
        settings: default_server_settings(),
        server_time: Some(now()),
        other: Default::default(),
    }
}

fn project_name(cwd: &str) -> String {
    std::path::Path::new(cwd)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_owned())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeShellInput {
    #[serde(default)]
    after_sequence: Option<u64>,
    #[serde(default)]
    http_snapshot_fallback: Option<bool>,
    #[serde(default)]
    request_completion_marker: Option<bool>,
}

/// STUB until orchestration is wired (another ticket replaces this registration): an empty
/// project/thread list at sequence 0, so the mobile home screen loads instead of erroring.
fn register_shell_stub(registry: &mut Registry) {
    registry.register_stream(
        "orchestration.subscribeShell",
        AuthScope::OrchestrationRead,
        |_, input: SubscribeShellInput| {
            let mut items = Vec::new();
            match input.after_sequence {
                // Nothing has happened since sequence 0: an empty replay.
                Some(0) => {}
                // A cursor this server never issued.
                Some(_) if input.http_snapshot_fallback == Some(true) => {
                    items.push(json!({"kind": "snapshot-required"}));
                }
                _ => items.push(json!({
                    "kind": "snapshot",
                    "snapshot": {
                        "schemaVersion": 1,
                        "snapshotSequence": 0,
                        "threads": [],
                        "archivedThreads": [],
                        "projects": [],
                    },
                })),
            }
            if input.request_completion_marker == Some(true)
                && !items.iter().any(|i| i["kind"] == "snapshot-required")
            {
                items.push(json!({"kind": "synchronized"}));
            }
            stream::iter(items.into_iter().map(RpcResult::Ok)).chain(stream::pending())
        },
    );
}
