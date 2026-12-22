//! Settings → Providers maintenance on the owning environment.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use kiln_client::session::RpcSession;
use kiln_protocol::auth::AuthScope;
use serde_json::{Value, json};

use super::{ClientBackend, Shared};
use crate::model::{
    ConnectionState, Update,
    providers::{ProviderMaintenance, ProviderUpdateTarget},
};

impl ClientBackend {
    pub(super) fn update_provider(&self, target: ProviderUpdateTarget) {
        let client = self.shared.registry.get(target.environment_id.as_str());
        let shared = self.shared.clone();
        self.shared.handle.spawn(async move {
            let result = async {
                let client = client.as_deref().ok_or("Environment is offline")?;
                let session = authorized_session(client).await?;
                request_update(&session, &target).await
            }
            .await;
            finish(&shared, target, result.err());
        });
    }

    pub(super) fn update_all_providers(&self, targets: Vec<ProviderUpdateTarget>) {
        let mut hosts: HashMap<_, Vec<_>> = HashMap::new();
        for target in targets {
            hosts
                .entry(target.environment_id.clone())
                .or_default()
                .push(target);
        }
        for (environment, targets) in hosts {
            let client = self.shared.registry.get(environment.as_str());
            let shared = self.shared.clone();
            self.shared.handle.spawn(async move {
                let Some(client) = client else {
                    finish_host(&shared, targets, "Environment is offline");
                    return;
                };
                match authorized_session(&client).await {
                    Ok(session) => update_host(&shared, &client, &session, targets).await,
                    Err(error) => finish_host(&shared, targets, &error),
                }
            });
        }
    }
}

async fn authorized_session(
    client: &kiln_client::environment::EnvironmentClient,
) -> Result<RpcSession, String> {
    let session = client.session().ok_or("Environment is offline")?;
    let scopes = kiln_client::peer_links::session_scopes(client)
        .await
        .map_err(|error| error.to_string())?;
    if !scopes.contains(&AuthScope::ProvidersManage) {
        return Err("Requires providers:manage".into());
    }
    Ok(session)
}

async fn request_update(
    session: &RpcSession,
    target: &ProviderUpdateTarget,
) -> Result<Value, String> {
    session
        .call(
            "server.updateProvider",
            json!({"provider": target.driver, "instanceId": target.instance_id}),
        )
        .await
        .map_err(|error| error.to_string())
}

async fn update_host(
    shared: &Arc<Shared>,
    client: &kiln_client::environment::EnvironmentClient,
    session: &RpcSession,
    targets: Vec<ProviderUpdateTarget>,
) {
    let mut attempted_installations = HashSet::new();
    let mut relayed_outcomes = HashSet::new();
    let mut reply = None;
    for target in targets {
        // The RPC's full provider list can arrive before the corresponding config stream event.
        // Use it for scheduling only. The stream remains authoritative for the desktop.
        let before = reply
            .take()
            .or_else(|| {
                client
                    .config()
                    .read()
                    .as_ref()
                    .map(|config| config.providers.clone())
            })
            .unwrap_or_default();
        let mut error = None;
        if let Some(provider) = find_provider(&before, &target)
            && ProviderMaintenance::new(provider)
                .update_blocker(ConnectionState::Connected, Some(true))
                .is_none()
            && !relayed_outcomes.contains(&target.instance_id)
            && installation_id(provider)
                .is_none_or(|id| attempted_installations.insert(id.to_owned()))
        {
            match request_update(session, &target).await {
                Ok(mut answer) => {
                    if let Some(after) = answer["providers"].as_array_mut() {
                        if installation_id(provider).is_none() {
                            record_sibling_outcomes(&before, after, &target, &mut relayed_outcomes);
                        }
                        reply = Some(std::mem::take(after));
                    }
                }
                Err(reason) => error = Some(reason),
            }
        }
        reply.get_or_insert(before);
        finish(shared, target, error);
    }
}

fn find_provider<'a>(providers: &'a [Value], target: &ProviderUpdateTarget) -> Option<&'a Value> {
    providers
        .iter()
        .find(|p| p["instanceId"] == target.instance_id && p["driver"] == target.driver)
}

fn installation_id(provider: &Value) -> Option<&str> {
    provider["installationId"]
        .as_str()
        .filter(|id| !id.is_empty())
}

fn record_sibling_outcomes(
    before: &[Value],
    after: &[Value],
    target: &ProviderUpdateTarget,
    relayed: &mut HashSet<String>,
) {
    let Some(updated) = find_provider(after, target) else {
        return;
    };
    let outcome = &updated["updateState"];
    if !matches!(
        outcome["status"].as_str(),
        Some("succeeded" | "unchanged" | "failed")
    ) {
        return;
    }
    // T3 mirrors the terminal state to enabled siblings that share the installation. Compare
    // both snapshots so a retained outcome from an earlier update can't hide a distinct CLI.
    for sibling in after {
        if sibling["driver"] == target.driver
            && sibling["updateState"] == *outcome
            && let Some(id) = sibling["instanceId"].as_str()
            && id != target.instance_id
            && !before
                .iter()
                .any(|previous| previous["instanceId"] == id && previous["updateState"] == *outcome)
        {
            relayed.insert(id.to_owned());
        }
    }
}

fn finish_host(shared: &Shared, targets: Vec<ProviderUpdateTarget>, error: &str) {
    for target in targets {
        finish(shared, target, Some(error.to_owned()));
    }
}

fn finish(shared: &Shared, target: ProviderUpdateTarget, error: Option<String>) {
    shared.broadcast(Update::ProviderUpdateFinished { target, error });
}
