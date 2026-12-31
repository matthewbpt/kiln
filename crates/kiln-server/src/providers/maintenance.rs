//! Server-owned provider updates. The wire only selects an instance. A command is derived
//! from the same executable the registry probes and is verified again before it runs.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use semver::Version;
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::{Entry, ProviderRegistry, check_version, locate};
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

/// The updater and prefix are derived independently of instance env and launch arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Installation {
    id: String,
    prefix: PathBuf,
    package: &'static str,
    node: PathBuf,
    npm: PathBuf,
}

impl Installation {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn resolve(driver: &str, binary: &Path) -> Option<Self> {
        let (package, command) = match driver {
            "codex" => ("@openai/codex", "codex"),
            "claudeAgent" => ("@anthropic-ai/claude-code", "claude"),
            _ => return None,
        };
        let binary = executable(binary)?;
        let prefix = binary.ancestors().skip(1).find_map(|dir| {
            let prefix = dir.ancestors().nth(4)?;
            if prefix.join("lib/node_modules").join(package) != dir {
                return None;
            }
            (package_bin(dir, package, command).as_ref() == Some(&binary)
                && executable(&prefix.join("bin").join(command)).as_ref() == Some(&binary))
            .then(|| prefix.to_owned())
        })?;
        let (node, npm) = npm_in(&prefix.join("bin")).or_else(|| {
            let launcher = locate("npm")?;
            npm_in(launcher.parent()?)
        })?;
        let mut digest = Sha256::new();
        digest.update(prefix.as_os_str().as_encoded_bytes());
        digest.update([0]);
        digest.update(package);
        Some(Self {
            id: hex::encode(digest.finalize()),
            prefix,
            package,
            node,
            npm,
        })
    }

    fn npm(&self, operation: &str) -> Command {
        let mut command = Command::new(&self.node);
        command
            .arg(&self.npm)
            .args([operation, "-g", "--prefix"])
            .arg(&self.prefix)
            .current_dir(&self.prefix)
            .stdin(Stdio::null());
        command
    }

    fn install_command(&self) -> Command {
        let mut command = self.npm("install");
        command
            .arg(format!("--allow-scripts={}", self.package))
            .arg(format!("{}@latest", self.package));
        command
    }

    fn display_command(&self) -> Option<String> {
        let command = self.install_command();
        let command = command.as_std();
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| Some(format!("'{}'", arg.to_str()?.replace('\'', "'\\''"))))
            .collect::<Option<Vec<_>>>()
            .map(|args| args.join(" "))
    }

    async fn latest(&self, registry: &ProviderRegistry, current: &Version) -> Option<Version> {
        let mut command = self.npm("outdated");
        command.args([
            "--json",
            self.package,
            "--fetch-retries=0",
            "--fetch-timeout=5000",
        ]);
        let (status, output) =
            tokio::time::timeout(Duration::from_secs(8), run(registry, command, true))
                .await
                .ok()?
                .ok()?;
        if !matches!(status.code(), Some(0 | 1)) {
            return None;
        }
        let output: Value = serde_json::from_slice(&output).ok()?;
        let packages = output.as_object()?;
        if packages.is_empty() && status.success() {
            return Some(current.clone());
        }
        let release = packages.get(self.package)?;
        if packages.contains_key("error") {
            return None;
        }
        version(release["latest"].as_str())
    }
}

fn executable(path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    let metadata = path.metadata().ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(path)
}

fn package_bin(dir: &Path, name: &str, bin: &str) -> Option<PathBuf> {
    let manifest = std::fs::read(dir.join("package.json")).ok()?;
    let manifest: Value = serde_json::from_slice(&manifest).ok()?;
    if manifest["name"] != name {
        return None;
    }
    let entry = manifest["bin"]
        .as_str()
        .or_else(|| manifest["bin"][bin].as_str())?;
    let path = executable(&dir.join(entry))?;
    path.starts_with(dir).then_some(path)
}

fn npm_in(bin: &Path) -> Option<(PathBuf, PathBuf)> {
    let npm = executable(&bin.join("npm"))?;
    // Homebrew's bin links run into its npm keg. Verify the canonical launcher against its
    // own package manifest rather than relying on the spelling of the PATH entry.
    let package = npm.parent()?.parent()?;
    if package_bin(package, "npm", "npm").as_ref() != Some(&npm) {
        return None;
    }
    Some((executable(&bin.join("node"))?, npm))
}

/// Keep only the small JSON reply needed to check releases. Installer
/// output can contain local paths or registry credentials and is never sent to readers.
async fn run(
    registry: &ProviderRegistry,
    mut command: Command,
    capture: bool,
) -> io::Result<(std::process::ExitStatus, Vec<u8>)> {
    command.stderr(Stdio::null()).stdout(if capture {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut process = registry.processes().spawn(&mut command)?;
    let child = process.child();
    async fn read(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
        let mut output = Vec::new();
        if let Some(mut pipe) = pipe {
            (&mut pipe).take(32 * 1024).read_to_end(&mut output).await?;
            tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
        }
        Ok(output)
    }
    let stdout = child.stdout.take();
    tokio::try_join!(child.wait(), read(stdout))
}

fn version(raw: Option<&str>) -> Option<Version> {
    Version::parse(raw?.trim_start_matches('v')).ok()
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
                Some("Manual update required for this installation."),
            );
            return;
        };
        let releases = self.releases.read().unwrap();
        let release = releases
            .get(&installation.id)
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
            .get(&installation.id)
            .is_some_and(active)
    }

    pub(super) async fn refresh_release(
        &self,
        registry: &ProviderRegistry,
        installation: &Installation,
        raw: Option<&str>,
    ) {
        let Some(current) = version(raw) else { return };
        if self
            .releases
            .read()
            .unwrap()
            .get(&installation.id)
            .is_some_and(|release| release.current == current && release.expires > Instant::now())
        {
            return;
        }
        self.check_release(registry, installation, current).await;
    }

    async fn check_release(
        &self,
        registry: &ProviderRegistry,
        installation: &Installation,
        current: Version,
    ) -> Option<Version> {
        let latest = installation.latest(registry, &current).await;
        let expires = Instant::now() + Duration::from_secs(if latest.is_some() { 300 } else { 60 });
        self.releases.write().unwrap().insert(
            installation.id.clone(),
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

    fn set_state(&self, registry: &ProviderRegistry, installation: &Installation, state: Value) {
        self.updates
            .write()
            .unwrap()
            .insert(installation.id.clone(), state);
        registry.notify_providers_changed();
    }
}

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

fn installation(
    registry: &ProviderRegistry,
    driver: &str,
    id: &str,
) -> Option<(Entry, Installation)> {
    let entry = registry
        .entries
        .read()
        .unwrap()
        .iter()
        .find(|entry| {
            entry.driver == driver && entry.instance_id == id && entry.usable().is_some()
        })?
        .clone();
    let installation = entry.installation.clone()?;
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
    let (_, installation) = installation(registry, &driver, &id).ok_or_else(|| {
        update_error(&driver, "This provider does not support one-click updates.")
    })?;
    let updating = state.orchestrator.inner.work_gate.provider_update();
    let updating = updating.ok_or_else(|| update_error(&driver, crate::work::CLOSED))?;
    {
        let mut updates = registry.maintenance.updates.write().unwrap();
        if updates.get(&installation.id).is_some_and(active) {
            return Err(update_error(
                &driver,
                "This installation already has an update in progress.",
            ));
        }
        updates.insert(
            installation.id.clone(),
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
            Ok(Some(version)) => ("succeeded", format!("Installed version {version}.")),
            Ok(None) => ("unchanged", "The installed version did not change.".into()),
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

async fn perform_update(
    registry: &ProviderRegistry,
    driver: &str,
    id: &str,
    expected: &Installation,
    cwd: &Path,
    started: &str,
) -> Result<Option<Version>, String> {
    let verify = || {
        registry.reconfigure();
        installation(registry, driver, id)
            .filter(|(_, actual)| actual == expected)
            .map(|(entry, _)| {
                entry
                    .config
                    .expect("verified installation has configuration")
            })
            .ok_or_else(|| "The provider installation changed. Refresh and try again.".to_owned())
    };
    let config = verify()?;
    let (before, failure) = check_version(&config, cwd).await;
    let before = version(before.as_deref())
        .filter(|_| failure.is_none())
        .ok_or("Could not verify the installed CLI version.")?;
    let maintenance = &registry.maintenance;
    let latest = maintenance
        .check_release(registry, expected, before.clone())
        .await
        .ok_or(
            "Could not verify the latest release. Check the registry connection and try again.",
        )?;
    if !before.cmp_precedence(&latest).is_lt() {
        registry.probe_installation(cwd.to_owned(), expected).await;
        return Ok(None);
    }
    let config = verify()?;
    maintenance.set_state(
        registry,
        expected,
        update_state(
            "running",
            Some(started),
            None,
            "Installing the latest release with npm.",
        ),
    );
    let result = run(registry, expected.install_command(), false).await;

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
    let (status, _) = result.map_err(|error| format!("Could not run npm: {error}"))?;
    if !status.success() {
        return Err(format!("npm update failed ({status})."));
    }
    let (after, failure) = check_version(&config, cwd).await;
    let after = version(after.as_deref())
        .filter(|_| failure.is_none())
        .ok_or("npm completed, but the updated CLI version could not be verified.")?;
    Ok((after != before).then_some(after))
}
