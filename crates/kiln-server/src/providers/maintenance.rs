//! Server-owned provider updates. The wire only selects an instance. A command is derived
//! from the same executable the registry probes and is verified again before it runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use semver::Version;
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::{Value, json};

use super::installation::{Installation, ReleaseSources, run, version};
use super::{Entry, ProviderRegistry, check_version};
use crate::ServerState;
use crate::rpc::{RpcError, RpcResult};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateInput {
    #[serde(deserialize_with = "provider_slug")]
    provider: String,
    #[serde(default, deserialize_with = "optional_instance_slug")]
    instance_id: Option<String>,
    #[serde(default, deserialize_with = "optional_target_version")]
    target_version: Option<String>,
}

fn provider_slug<'de, D: Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    let value = String::deserialize(decoder)?;
    let trimmed = value.trim();
    if !crate::provider_settings::is_slug(trimmed) {
        return Err(D::Error::custom("expected a provider slug"));
    }
    Ok(trimmed.to_owned())
}

fn optional_instance_slug<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<String>, D::Error> {
    provider_slug(decoder).map(Some)
}

fn optional_target_version<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<String>, D::Error> {
    let value = String::deserialize(decoder)?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(D::Error::custom("expected a nonempty target version"));
    }
    Ok(Some(trimmed.to_owned()))
}

pub(super) fn now() -> String {
    kiln_protocol::time::Timestamp::from(chrono::Utc::now()).to_string()
}

struct Release {
    current: Version,
    latest: Option<Version>,
    checked_at: String,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Maintenance {
    releases: RwLock<HashMap<String, Release>>,
    updates: RwLock<HashMap<String, Value>>,
    // Even different packages can share an npm prefix. Keep one package mutation running
    // at a time on this server, through verification of the resulting installation.
    install_gate: tokio::sync::Mutex<()>,
    pub(super) sources: ReleaseSources,
}

impl Maintenance {
    pub(super) fn decorate(&self, provider: &mut Value, entry: &Entry) {
        if !entry.enabled {
            return;
        }
        if let Some(id) = &entry.maintenance_id {
            provider["installationId"] = json!(id);
            if let Some(state) = self.updates.read().unwrap().get(id) {
                provider["updateState"] = state.clone();
            }
        }
        if entry.spec.is_none() {
            return;
        }
        let current = version(entry.version.as_deref());
        let Some(installation) = &entry.installation else {
            provider["versionAdvisory"] = advisory(
                &entry.version,
                None,
                None,
                None,
                // Nothing is said before the first check of who owns the executable.
                entry
                    .ownership_checked
                    .then_some("Manual update required for this installation."),
            );
            return;
        };
        let releases = self.releases.read().unwrap();
        let release = releases
            .get(installation.id())
            .filter(|release| Some(&release.current) == current.as_ref());
        provider["versionAdvisory"] = advisory(
            &entry.version,
            release,
            entry.failure.is_none().then_some(installation),
            current.as_ref(),
            None,
        );
    }

    pub(super) fn busy(&self, installation: &Installation) -> bool {
        self.updates
            .read()
            .unwrap()
            .get(installation.id())
            .is_some_and(active)
    }

    pub(super) async fn refresh_release(
        &self,
        registry: &ProviderRegistry,
        installation: &Installation,
        raw: Option<&str>,
        cwd: &Path,
    ) {
        let Some(current) = version(raw) else { return };
        if self
            .releases
            .read()
            .unwrap()
            .get(installation.id())
            .is_some_and(|release| release.current == current && release.expires > Instant::now())
        {
            return;
        }
        self.check_release(registry, installation, current, cwd)
            .await;
    }

    async fn check_release(
        &self,
        registry: &ProviderRegistry,
        installation: &Installation,
        current: Version,
        cwd: &Path,
    ) -> Option<Version> {
        let latest = installation
            .latest(registry.processes(), &self.sources, cwd, &current)
            .await;
        let expires = Instant::now() + Duration::from_secs(if latest.is_some() { 300 } else { 60 });
        self.releases.write().unwrap().insert(
            installation.id().to_owned(),
            Release {
                current,
                latest: latest.clone(),
                checked_at: now(),
                expires,
            },
        );
        registry.notify_providers_changed();
        latest
    }

    fn updating(&self, registry: &ProviderRegistry, instance: &str) -> bool {
        let entries = registry.entries.read().unwrap();
        let updates = self.updates.read().unwrap();
        entries
            .iter()
            .filter(|entry| entry.instance_id == instance)
            .filter_map(|entry| entry.maintenance_id.as_ref())
            .any(|id| updates.get(id).is_some_and(active))
    }

    fn set_state(&self, registry: &ProviderRegistry, installation: &Installation, state: Value) {
        self.updates
            .write()
            .unwrap()
            .insert(installation.id().to_owned(), state);
        registry.notify_providers_changed();
    }
}

const ALREADY_UPDATING: &str = "This installation already has an update in progress.";

fn active(state: &Value) -> bool {
    matches!(state["status"].as_str(), Some("queued" | "running"))
}

fn advisory(
    raw: &Option<String>,
    release: Option<&Release>,
    updater: Option<&Installation>,
    current: Option<&Version>,
    message: Option<&str>,
) -> Value {
    let latest = release.and_then(|release| release.latest.as_ref());
    let status = match current.zip(latest) {
        Some((current, latest)) if current.cmp_precedence(latest).is_lt() => "behind_latest",
        Some(_) => "current",
        None => "unknown",
    };
    json!({
        "status": status,
        "currentVersion": raw,
        "latestVersion": latest.map(ToString::to_string),
        "canUpdate": updater.is_some(),
        "updateCommand": updater.and_then(Installation::display_command),
        "checkedAt": release.map(|release| &release.checked_at),
        "message": message,
    })
}

fn update_state(
    status: &str,
    started: Option<&str>,
    finished: Option<String>,
    message: &str,
) -> Value {
    json!({
        "status": status, "startedAt": started, "finishedAt": finished,
        "message": message, "output": null,
    })
}

fn update_error(driver: &str, reason: &str) -> RpcError {
    RpcError::Fail(
        json!({"_tag": "ServerProviderUpdateError", "provider": driver, "reason": reason}),
    )
}

/// Who owns the instance's executable right now.
async fn installation(
    registry: &ProviderRegistry,
    driver: &str,
    id: &str,
    cwd: &Path,
) -> Option<(Entry, Installation)> {
    if !registry.locates(driver) {
        return None;
    }
    let entry = registry
        .entries
        .read()
        .unwrap()
        .iter()
        .find(|entry| {
            entry.driver == driver && entry.instance_id == id && entry.usable().is_some()
        })?
        .clone();
    let installation = registry.resolve_ownership(&entry, cwd).await?;
    Some((entry, installation))
}

pub(crate) async fn update(state: Arc<ServerState>, input: UpdateInput) -> RpcResult<Value> {
    let driver = input.provider;
    // Kiln has no compatibility manifest recommending a specific release.
    if input.target_version.is_some() {
        return Err(update_error(
            &driver,
            "This installation cannot update to a specific version.",
        ));
    }
    let id = input.instance_id.unwrap_or_else(|| driver.clone());
    let registry = &state.orchestrator.inner.providers;
    // Asked first: mid-install the executable can be gone, and with it who owns it.
    if registry.maintenance.updating(registry, &id) {
        return Err(update_error(&driver, ALREADY_UPDATING));
    }
    let cwd = PathBuf::from(&state.cwd);
    let (_, installation) = installation(registry, &driver, &id, &cwd)
        .await
        .ok_or_else(|| {
            update_error(&driver, "This provider does not support one-click updates.")
        })?;
    let updating = state.orchestrator.inner.work_gate.provider_update();
    let updating = updating.ok_or_else(|| update_error(&driver, crate::work::CLOSED))?;
    {
        let mut updates = registry.maintenance.updates.write().unwrap();
        if updates.get(installation.id()).is_some_and(active) {
            return Err(update_error(&driver, ALREADY_UPDATING));
        }
        updates.insert(
            installation.id().to_owned(),
            update_state("queued", None, None, "Waiting to update the provider."),
        );
    }
    registry.notify_providers_changed();

    // The JoinHandle belongs to the RPC, but dropping it on disconnect leaves the task running.
    tokio::spawn(async move {
        let _updating = updating;
        let registry = &state.orchestrator.inner.providers;
        let maintenance = &registry.maintenance;
        let _gate = maintenance.install_gate.lock().await;
        let started = now();
        maintenance.set_state(
            registry,
            &installation,
            update_state(
                "running",
                Some(&started),
                None,
                "Checking the installed version and latest release.",
            ),
        );
        let cwd = PathBuf::from(&state.cwd);
        let result = perform_update(registry, &driver, &id, &installation, &cwd, &started).await;
        let (status, message) = match result {
            Ok(Outcome::Updated(version)) => ("succeeded", format!("Installed version {version}.")),
            Ok(Outcome::Unchanged) => ("unchanged", "The installed version did not change.".into()),
            Ok(Outcome::StillOutdated) => (
                "unchanged",
                "The update ran, but the installed version is still behind the latest release."
                    .into(),
            ),
            Err(reason) => ("failed", reason),
        };
        maintenance.set_state(
            registry,
            &installation,
            update_state(status, Some(&started), Some(now()), &message),
        );
        json!({"providers": registry.server_providers(&state.home, &now())})
    })
    .await
    .map_err(RpcError::defect)
}

enum Outcome {
    Updated(Version),
    Unchanged,
    StillOutdated,
}

async fn perform_update(
    registry: &ProviderRegistry,
    driver: &str,
    id: &str,
    expected: &Installation,
    cwd: &Path,
    started: &str,
) -> Result<Outcome, String> {
    let verify = || async {
        registry.reconfigure();
        installation(registry, driver, id, cwd)
            .await
            .filter(|(_, actual)| actual == expected)
            .map(|(entry, _)| {
                entry
                    .config
                    .expect("verified installation has configuration")
            })
            .ok_or_else(|| "The provider installation changed. Refresh and try again.".to_owned())
    };
    let config = verify().await?;
    let (before, failure) = check_version(&config, cwd).await;
    let before = version(before.as_deref())
        .filter(|_| failure.is_none())
        .ok_or("Could not verify the installed CLI version.")?;
    let maintenance = &registry.maintenance;
    let latest = maintenance
        .check_release(registry, expected, before.clone(), cwd)
        .await;
    // npm cannot install what it cannot look up; the other updaters find their own release.
    if latest.is_none() && expected.is_npm() {
        return Err(
            "Could not verify the latest release. Check the registry connection and try again."
                .into(),
        );
    }
    let outdated = |version: &Version| {
        latest
            .as_ref()
            .is_some_and(|latest| version.cmp_precedence(latest).is_lt())
    };
    if latest.is_some() && !outdated(&before) {
        registry.probe_installation(cwd.to_owned(), expected).await;
        return Ok(Outcome::Unchanged);
    }
    let config = verify().await?;
    maintenance.set_state(
        registry,
        expected,
        update_state(
            "running",
            Some(started),
            None,
            &format!(
                "Installing the latest release with {}.",
                expected.installer()
            ),
        ),
    );
    let result = run(registry.processes(), expected.update_command(cwd), false).await;

    maintenance.set_state(
        registry,
        expected,
        update_state(
            "running",
            Some(started),
            None,
            "Rechecking the installed version and provider catalog.",
        ),
    );
    registry.reconfigure();
    registry.probe_installation(cwd.to_owned(), expected).await;
    let installer = expected.installer();
    let (status, _) = result.map_err(|error| format!("Could not run {installer}: {error}"))?;
    if !status.success() {
        return Err(format!("The update with {installer} failed ({status})."));
    }
    let (after, failure) = check_version(&config, cwd).await;
    let after = version(after.as_deref())
        .filter(|_| failure.is_none())
        .ok_or("The update ran, but the updated CLI version could not be verified.")?;
    Ok(if outdated(&after) {
        Outcome::StillOutdated
    } else if after == before {
        Outcome::Unchanged
    } else {
        Outcome::Updated(after)
    })
}
