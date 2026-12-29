//! This computer's server in Settings: its addresses and paired devices mirrored into
//! [`NetworkAccess`] updates, and the commands that change them (network access, pairing links,
//! revoking devices).

use std::sync::Arc;

use kiln_client::access::AccessState;
use kiln_client::environment::{AccessSubscription, EnvironmentClient};
use kiln_protocol::auth::{
    AuthClientSession, AuthPairingLink, build_pairing_app_link, build_pairing_url,
};

use kiln_server::control::Work;

use super::{ClientBackend, Shared};
use crate::host::{HostStatus, ServerControl, Unasked};
use crate::model::network::{
    Address, AddressKind, BuiltInTailscale, NetworkAccess, PairedDevice, PendingPairing,
    ServerAction, TailnetState,
};
use crate::model::{Command, CreatedPairing, Update};
use crate::network::EndpointKind;

/// What the pairing links the app makes are called in the server's list.
const PAIRING_LABEL: &str = "Pairing link from Kiln";

fn address(endpoint: &crate::network::Endpoint) -> Address {
    Address {
        kind: match endpoint.kind {
            EndpointKind::Loopback => AddressKind::ThisMachine,
            EndpointKind::Lan => AddressKind::LocalNetwork,
            EndpointKind::Tailscale => AddressKind::Tailscale,
            EndpointKind::Vpn => AddressKind::Vpn,
        },
        label: endpoint.label.clone(),
        description: endpoint.description.clone(),
        url: endpoint.url.clone(),
    }
}

fn device(session: &AuthClientSession) -> PairedDevice {
    PairedDevice {
        session_id: session.session_id.clone(),
        label: session
            .client
            .label
            .clone()
            .unwrap_or_else(|| "Unnamed device".to_owned()),
        device_type: session.client.device_type.as_str().to_owned(),
        os: session.client.os.clone(),
        connected: session.connected,
        current: session.current,
        issued_at: session.issued_at.as_datetime(),
        last_connected_at: session.last_connected_at.map(|at| at.as_datetime()),
    }
}

fn pending(link: &AuthPairingLink) -> PendingPairing {
    PendingPairing {
        id: link.id.clone(),
        label: link.label.clone(),
        expires_at: link.expires_at.as_datetime(),
    }
}

/// What Settings shows, from the server's status and (when known) its access list.
pub fn view(status: &HostStatus, access: Option<&AccessState>) -> NetworkAccess {
    let snapshot = access.and_then(|access| access.snapshot.as_ref());
    NetworkAccess {
        hosting: status.hosting,
        started_by_app: status.started_by_app,
        stops_on_quit: status.stops_on_quit,
        port: status.port,
        remote_access: status.exposure.is_remote(),
        switching: status.switching,
        notice: status.notice.clone(),
        addresses: status.endpoints.iter().map(address).collect(),
        devices: snapshot
            .map(|snapshot| snapshot.client_sessions.iter().map(device).collect())
            .unwrap_or_default(),
        pending: snapshot
            .map(|snapshot| snapshot.pairing_links.iter().map(pending).collect())
            .unwrap_or_default(),
        devices_error: match (access, snapshot) {
            (Some(access), None) => access.error.clone(),
            _ => None,
        },
        tailscale: status.tailscale.available.then(|| BuiltInTailscale {
            enabled: status.tailscale.enabled,
            hostname: status.tailscale.hostname.clone(),
            state: TailnetState::from_status(status.tailscale.status.as_ref()),
            can_toggle: status.controllable(),
        }),
        server: status.server.clone(),
    }
}

impl ClientBackend {
    /// Mirrors the server's status and access list into [`Update::NetworkAccessChanged`].
    pub fn with_server(self, host: Arc<ServerControl>) -> Self {
        let _ = self.shared.host.set(host.clone());
        let task = self
            .shared
            .handle
            .spawn(watch_network(self.shared.clone(), host));
        *self.shared.network_task.lock().unwrap() = Some(task);
        self
    }

    pub(super) fn network_command(&self, command: Command) {
        let Some(host) = self.shared.host.get().cloned() else {
            return;
        };
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            match command {
                Command::RefreshNetworkAccess => host.refresh_addresses().await,
                Command::SetRemoteAccess { enabled } => {
                    if let Err(message) = host.set_remote_access(enabled).await {
                        shared.broadcast(Update::ActionFailed { message });
                    }
                }
                Command::ControlServer { action, confirmed } => {
                    if !confirmed && action != ServerAction::Start {
                        let work = host.work().await;
                        if !work.as_ref().is_ok_and(Work::is_empty) {
                            let work = work.ok();
                            shared.broadcast(Update::ConfirmServerAction { action, work });
                            return;
                        }
                    }
                    let result = match confirmed {
                        true => host.perform(action).await.map(|()| Unasked::Done),
                        false => host.perform_unasked(action).await,
                    };
                    match result {
                        Ok(Unasked::Done) => {}
                        Ok(Unasked::CutsOff(work)) => {
                            shared.broadcast(Update::ConfirmServerAction { action, work });
                        }
                        Err(message) => shared.broadcast(Update::ActionFailed { message }),
                    }
                }
                Command::RestartServerWhenIdle(wait) => {
                    if let Err(message) = host.restart_when_idle(wait).await {
                        shared.broadcast(Update::ActionFailed { message });
                    }
                }
                Command::AskServerWork => {
                    shared.broadcast(Update::ServerWork(host.work().await.ok()));
                }
                Command::StopServer { confirmed } => {
                    let result = match confirmed {
                        true => host.stop_server().await.map(|()| Unasked::Done),
                        false => host.stop_server_unasked().await,
                    };
                    shared.broadcast(match result {
                        Ok(Unasked::Done) => Update::ServerStopped(Ok(())),
                        Ok(Unasked::CutsOff(work)) => Update::ServerStopCutsOff(work),
                        Err(reason) => Update::ServerStopped(Err(reason)),
                    });
                }
                Command::SetBuiltInTailscale { enabled } => {
                    if let Err(message) = host.set_tailscale(enabled).await {
                        shared.broadcast(Update::ActionFailed { message });
                    }
                }
                Command::SetTailscaleHostname { name } => {
                    let name = Some(name).filter(|name| !name.trim().is_empty());
                    if let Err(message) = host.set_tailscale_hostname(name).await {
                        shared.broadcast(Update::ActionFailed { message });
                    }
                }
                Command::CreatePairingLink { base_url } => {
                    let result = create_pairing_link(client, &base_url).await;
                    shared.broadcast(Update::PairingLinkCreated(result));
                }
                Command::RevokeDevice { session_id } => {
                    if let Some(client) = client
                        && let Err(error) = client.revoke_client_session(&session_id).await
                    {
                        failed(&shared, "Could not revoke the device", error);
                    }
                }
                Command::RevokePairingLink { id } => {
                    if let Some(client) = client
                        && let Err(error) = client.revoke_pairing_link(&id).await
                    {
                        failed(&shared, "Could not cancel the pairing link", error);
                    }
                }
                Command::RevokeOtherDevices => {
                    if let Some(client) = client
                        && let Err(error) = client.revoke_other_client_sessions().await
                    {
                        failed(&shared, "Could not revoke the other devices", error);
                    }
                }
                _ => {}
            }
        });
    }
}

fn failed(shared: &Shared, what: &str, error: kiln_client::environment::MutationError) {
    shared.broadcast(Update::ActionFailed {
        message: format!("{what}: {error}"),
    });
}

async fn create_pairing_link(
    client: Option<Arc<EnvironmentClient>>,
    base_url: &str,
) -> Result<CreatedPairing, String> {
    let client = client.ok_or("This computer's server is not running.")?;
    let base = url::Url::parse(base_url).map_err(|error| format!("{base_url}: {error}"))?;
    let credential = client
        .create_pairing_credential(Some(PAIRING_LABEL.to_owned()))
        .await
        .map_err(|error| format!("Could not make a pairing link: {error}"))?;
    let url = build_pairing_url(&base, &credential.credential);
    Ok(CreatedPairing {
        app_link: build_pairing_app_link(&url),
        url,
        base_url: base_url.to_owned(),
        expires_at: credential.expires_at.as_datetime(),
    })
}

/// Publishes the view whenever the server's status, the local environment or its access list
/// changes. The access list is only subscribed while the local environment exists.
async fn watch_network(shared: Arc<Shared>, host: Arc<ServerControl>) {
    let mut host_changes = host.watch();
    let mut environments = shared.registry.environments().subscribe();
    let mut subscription: Option<(Arc<EnvironmentClient>, AccessSubscription)> = None;
    let mut access_changes = None;
    loop {
        let client = shared
            .local_environment_id
            .as_deref()
            .and_then(|id| shared.registry.get(id));
        let same = match (&subscription, &client) {
            (Some((current, _)), Some(client)) => Arc::ptr_eq(current, client),
            (None, None) => true,
            _ => false,
        };
        if !same {
            subscription = client.map(|client| {
                let access = client.subscribe_access();
                (client, access)
            });
            access_changes = subscription
                .as_ref()
                .map(|(_, access)| access.state().subscribe());
        }
        let status = host.status();
        let access = subscription
            .as_ref()
            .map(|(_, access)| access.state().get());
        let next = view(&status, access.as_ref());
        shared.broadcast(Update::NetworkAccessChanged(Box::new(next)));
        tokio::select! {
            changed = host_changes.changed() => if changed.is_err() { return },
            alive = environments.changed() => if !alive { return },
            alive = async {
                match &mut access_changes {
                    Some(changes) => changes.changed().await,
                    None => std::future::pending().await,
                }
            } => if !alive { return },
        }
    }
}
