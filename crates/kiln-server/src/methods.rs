//! Built-in RPC methods: what a client needs to reach "ready" (`docs/reference/protocol.md` §2.9,
//! §3.2), with honest, minimal content.

use std::sync::Arc;

use futures::{StreamExt, stream};
use kiln_protocol::auth::AuthScope;
use kiln_protocol::server_config::{
    ServerConfig, ServerConfigEvent, ServerConfigStreamEvent, ServerLifecycleEvent,
    ServerLifecycleReady, ServerLifecycleStreamEvent, ServerLifecycleWelcome, ServerObservability,
    ServerProbeResult, SubscribeServerConfigInput,
};
use kiln_protocol::time::Timestamp;
use serde::Deserialize;
use serde_json::Value;

use crate::ServerState;
use crate::rpc::{Registry, RpcResult};

/// `server.updateSettings`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateSettingsInput {
    patch: Value,
    provider_instance_mutation: Option<Value>,
}

/// `requiredScopesForServerSettingsPatch`, and `providers:manage` for a provider instance
/// mutation (`RpcAuthorization.ts`).
fn update_settings_scopes(input: &UpdateSettingsInput) -> Vec<AuthScope> {
    let (mut providers, mut access, mut settings) = (false, false, false);
    // (T3 skips keys left `undefined`; on the wire those are absent, so every key counts.)
    for key in input
        .patch
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k)
    {
        match key.as_str() {
            "requireConnectDeviceApproval" | "enablePreviewTunnel" => access = true,
            "providers" | "providerInstances" | "usageLimitSources" | "textGenerators"
            | "secretProviders" => providers = true,
            _ => settings = true,
        }
    }
    if input.provider_instance_mutation.is_some() && !providers && !access && !settings {
        return vec![AuthScope::ProvidersManage];
    }
    providers |= input.provider_instance_mutation.is_some();
    let mut scopes = Vec::new();
    if settings || (!providers && !access) {
        scopes.push(AuthScope::SettingsWrite);
    }
    if providers {
        scopes.push(AuthScope::ProvidersManage);
    }
    if access {
        scopes.push(AuthScope::AccessWrite);
    }
    scopes
}

/// Payload for methods that take "any non-null" (clients send `{}`).
#[derive(Deserialize)]
struct AnyPayload(Value);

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

    let get_config_state = state.clone();
    registry.register_unary(
        "server.getConfig",
        AuthScope::OrchestrationRead,
        move |_, _: AnyPayload| {
            let state = get_config_state.clone();
            async move {
                refresh_editor_discovery(&state);
                Ok(server_config(&state))
            }
        },
    );

    // Settings → Providers' refresh: look for the binaries again, re-ask them for their models.
    let refresh_state = state.clone();
    registry.register_unary(
        "server.refreshProviders",
        AuthScope::OrchestrationRead,
        move |_, input: AnyPayload| {
            let state = refresh_state.clone();
            async move {
                let providers = &state.orchestrator.inner.providers;
                // `limitsOnly`: the usage-limits view refreshed; read the allowances (of the named
                // instance, when one is) and nothing else.
                if input.0["limitsOnly"] == true {
                    providers
                        .probe_usage(
                            std::path::PathBuf::from(&state.cwd),
                            input.0["instanceId"].as_str(),
                        )
                        .await;
                } else {
                    // With `cwd`: a composer there wants the instance's skills in that folder.
                    let folder = input.0["instanceId"].as_str().zip(input.0["cwd"].as_str());
                    let fresh = input.0["fresh"] == true;
                    let answered = match folder {
                        Some((id, cwd)) if !fresh => {
                            providers.refresh_workspace_skills(id, cwd, false).await
                        }
                        _ => false,
                    };
                    if !answered {
                        // A CLI installed (or moved) since is found again.
                        providers.reconfigure();
                        providers
                            .probe_models(std::path::PathBuf::from(&state.cwd))
                            .await;
                        if let Some((id, cwd)) = folder.filter(|_| fresh) {
                            providers.refresh_workspace_skills(id, cwd, true).await;
                        }
                    }
                }
                let mut shown = providers.server_providers(&state.home, &now());
                if input.0["usageLimitsCommand"] == true {
                    crate::providers::with_usage_limits_command(&mut shown);
                }
                Ok(serde_json::json!({ "providers": shown }))
            }
        },
    );

    let update_state = state.clone();
    registry.register_unary(
        "server.updateProvider",
        AuthScope::ProvidersManage,
        move |_, input| crate::providers::maintenance::update(update_state.clone(), input),
    );

    // T3's Settings switches (Labs → Linked environments, …): patch, save, tell subscribers.
    // With `providerInstanceMutation`, Settings → Providers: the registry follows at once, so
    // the next new thread already runs with the change.
    let settings_state = state.clone();
    registry.register_unary(
        "server.updateSettings",
        AuthScope::OrchestrationRead,
        move |ctx, input: UpdateSettingsInput| {
            let state = settings_state.clone();
            async move {
                ctx.require_scopes(&update_settings_scopes(&input))?;
                let settings = state
                    .settings
                    .update_with(&input.patch, input.provider_instance_mutation.as_ref())
                    .map_err(|error| {
                        crate::rpc::RpcError::Fail(error.to_wire(state.settings.path()))
                    })?;
                crate::providers::follow_settings_change(
                    &state.orchestrator,
                    std::path::PathBuf::from(&state.cwd),
                );
                Ok(settings)
            }
        },
    );

    // No instance narrows the runtime modes a provider offers.
    registry.register_unary(
        "server.getProviderRuntimeModeLimits",
        AuthScope::OrchestrationRead,
        |_, _: AnyPayload| async { Ok(serde_json::json!({"limits": []})) },
    );

    let config_state = state.clone();
    registry.register_stream(
        "subscribeServerConfig",
        AuthScope::OrchestrationRead,
        move |_, input: SubscribeServerConfigInput| {
            // Opt-ins only enable extra event kinds; provider statuses are sent to everyone.
            // `usageLimitsCommand` adds `/usage-limits` to providers that have limits to show.
            let usage_command = input.usage_limits_command == Some(true);
            // Settings changed after this point arrive as `settingsUpdated` (subscribed before
            // the snapshot is read, so no change falls between them).
            let mut settings = config_state.settings.subscribe();
            settings.mark_unchanged();
            let editors = config_state.editor_discovery.editors();
            let targets = config_state.editor_discovery.targets();
            let changes = config_state.orchestrator.inner.providers.changes();
            let support = config_state.orchestrator.inner.providers.terminal_support();
            let initial = discovery_snapshot(&config_state, usage_command);
            refresh_editor_discovery(&config_state);
            let discovery = stream::unfold(
                (config_state.clone(), editors, targets),
                move |(state, mut editors, mut targets)| async move {
                    tokio::select! {
                        change = editors.changed() => change.ok()?,
                        change = targets.changed() => change.ok()?,
                    }
                    let snapshot = discovery_snapshot(&state, usage_command);
                    Some((Ok(snapshot), (state, editors, targets)))
                },
            );
            let state = config_state.clone();
            let settings_updates = stream::unfold(settings, |mut settings| async move {
                settings.changed().await.ok()?;
                let current = settings.borrow_and_update().clone();
                Some((current, settings))
            })
            .map(|settings| {
                RpcResult::Ok(ServerConfigStreamEvent {
                    version: 1,
                    event: ServerConfigEvent::SettingsUpdated {
                        payload: serde_json::json!({ "settings": settings }),
                    },
                })
            });
            // The snapshot says where Terminal threads are possible, so another one follows when
            // that changes.
            let snapshots = state.clone();
            let updates = stream::unfold((changes, support), move |(mut changes, support)| {
                let state = snapshots.clone();
                async move {
                    changes.changed().await.ok()?;
                    let now = state.orchestrator.inner.providers.terminal_support();
                    let snapshot =
                        (now != support).then(|| discovery_snapshot(&state, usage_command));
                    Some((snapshot, (changes, now)))
                }
            })
            .flat_map(move |snapshot| {
                let mut providers = state
                    .orchestrator
                    .inner
                    .providers
                    .server_providers(&state.home, &now());
                if usage_command {
                    crate::providers::with_usage_limits_command(&mut providers);
                }
                let statuses = ServerConfigStreamEvent {
                    version: 1,
                    event: ServerConfigEvent::ProviderStatuses {
                        payload: serde_json::json!({"providers": providers}),
                    },
                };
                stream::iter(snapshot.into_iter().chain([statuses]).map(RpcResult::Ok))
            });
            stream::iter([RpcResult::Ok(initial)])
                .chain(stream::select(
                    discovery,
                    stream::select(updates, settings_updates),
                ))
                .chain(stream::pending())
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
                        environment: state.current_descriptor(),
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
                        environment: state.current_descriptor(),
                        update_outcome: None,
                    },
                },
            };
            stream::iter([RpcResult::Ok(welcome), Ok(ready)]).chain(stream::pending())
        },
    );
}

/// The current time as `DateTimeUtc` text.
fn now() -> String {
    Timestamp::from(chrono::Utc::now()).to_string()
}

fn refresh_editor_discovery(state: &ServerState) {
    state.editor_discovery.refresh(
        &state.editor,
        &state.ssh_host,
        state.tailscale_status.clone(),
    );
}

fn discovery_snapshot(state: &ServerState, usage_command: bool) -> ServerConfigStreamEvent {
    let mut config = server_config(state);
    if usage_command {
        crate::providers::with_usage_limits_command(&mut config.providers);
    }
    ServerConfigStreamEvent::snapshot(config)
}

fn server_config(state: &ServerState) -> ServerConfig {
    let home = state.home.display();
    let mut settings = state.settings.current();
    let settle = crate::settlement::SettleSettings::load(&state.home);
    settings["sidebarAutoSettleAfterDays"] = serde_json::json!(settle.after_days);
    settings["sidebarAutoSettleOnMerge"] = serde_json::json!(settle.on_merge);
    settings["sidebarAutoSettleKeepPullRequests"] = serde_json::json!(settle.keep_pull_requests);
    ServerConfig {
        environment: state.current_descriptor(),
        auth: state.auth.read().unwrap().clone(),
        cwd: state.cwd.clone(),
        keybindings_config_path: format!("{home}/keybindings.json"),
        keybindings: Vec::new(),
        issues: Vec::new(),
        providers: state
            .orchestrator
            .inner
            .providers
            .server_providers(&state.home, &now()),
        available_editors: state.editor_discovery.editors().borrow().clone(),
        remote_open_targets: state.editor_discovery.targets().borrow().clone(),
        observability: ServerObservability {
            logs_directory_path: format!("{home}/logs"),
            local_tracing_enabled: false,
            otlp_traces_enabled: false,
            otlp_metrics_enabled: false,
            otlp_logs_enabled: false,
        },
        settings,
        server_time: Some(now()),
        other: managed_roots(&state.orchestrator),
    }
}

/// Where "No project" threads and new projects live, so clients can offer them.
fn managed_roots(
    orchestrator: &crate::orchestrator::Orchestrator,
) -> std::collections::BTreeMap<String, Value> {
    let mut other = std::collections::BTreeMap::new();
    if let Some(scratch) = orchestrator.known_scratch_root() {
        other.insert(
            "scratchWorkspaceRoot".to_owned(),
            Value::from(scratch.display().to_string()),
        );
    }
    other.insert(
        "newProjectsRoot".to_owned(),
        Value::from(orchestrator.new_projects_root().display().to_string()),
    );
    other
}

fn project_name(cwd: &str) -> String {
    std::path::Path::new(cwd)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scopes(input: Value) -> Vec<AuthScope> {
        update_settings_scopes(&serde_json::from_value(input).unwrap())
    }

    #[test]
    fn update_settings_needs_t3s_scopes() {
        let mutation = json!({"operation": "remove", "instanceId": "codex"});
        assert_eq!(
            scopes(json!({"patch": {}, "providerInstanceMutation": mutation})),
            [AuthScope::ProvidersManage]
        );
        assert_eq!(
            scopes(json!({"patch": {"linkedEnvironmentsEnabled": true},
                          "providerInstanceMutation": mutation})),
            [AuthScope::SettingsWrite, AuthScope::ProvidersManage]
        );
        assert_eq!(
            scopes(json!({"patch": {"providerInstances": {}}})),
            [AuthScope::ProvidersManage]
        );
        assert_eq!(scopes(json!({"patch": {}})), [AuthScope::SettingsWrite]);
        assert_eq!(
            scopes(json!({"patch": {"enablePreviewTunnel": true}})),
            [AuthScope::AccessWrite]
        );
    }
}
