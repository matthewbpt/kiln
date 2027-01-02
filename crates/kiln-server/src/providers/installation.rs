//! Which installer owns a provider's executable, and how that installer is asked for releases
//! and told to update. Follows T3's `maintenanceResolver.ts` and its Claude and Codex drivers,
//! including which method wins when several seem to apply. Every command comes from ownership
//! proven on this machine, never from the client.

use std::ffi::OsString;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use regex::Regex;
use semver::Version;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::locate;
use kiln_git::project_file::strip_lenient_json;
use kiln_providers::process::Supervisor;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_MAX_BYTES: u64 = 256 * 1024;
const RELEASE_TIMEOUT: Duration = Duration::from_secs(4);
const WRAPPER_SCRIPT_MAX_BYTES: u64 = 16 * 1024;

/// Where native installers publish their releases, and where Claude's update channel is set.
#[derive(Clone, Debug)]
pub struct ReleaseSources {
    /// The channel `codex update` installs from, which can lag npm's latest tag.
    pub codex_url: String,
    /// The folder holding Claude's `latest` and `stable` channels.
    pub claude_url: String,
    /// `claude update` inherits the server's config directory, not an instance's.
    pub claude_config_dir: PathBuf,
    pub claude_managed_dir: PathBuf,
}

impl Default for ReleaseSources {
    fn default() -> Self {
        let inherited = std::env::var("CLAUDE_CONFIG_DIR").ok();
        let inherited = inherited.as_deref().map(str::trim).unwrap_or_default();
        let claude_config_dir = if inherited.is_empty() {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".claude")
        } else {
            PathBuf::from(inherited)
        };
        ReleaseSources {
            codex_url: "https://releases.openai.com/codex/channels/latest".into(),
            claude_url: "https://downloads.claude.ai/claude-code-releases".into(),
            claude_config_dir,
            claude_managed_dir: PathBuf::from(if cfg!(target_os = "macos") {
                "/Library/Application Support/ClaudeCode"
            } else {
                "/etc/claude-code"
            }),
        }
    }
}

/// What an instance's executable is looked at with.
pub(super) struct Context<'a> {
    /// The executable the registry runs.
    pub binary: &'a Path,
    /// The instance's own variables, over the server's.
    pub env: &'a [(String, String)],
    pub cwd: &'a Path,
    pub processes: &'a Supervisor,
}

impl Context<'_> {
    fn var(&self, name: &str) -> Option<OsString> {
        let own = self.env.iter().rev().find(|(key, _)| key == name);
        own.map(|(_, value)| OsString::from(value))
            .or_else(|| std::env::var_os(name))
    }

    /// The first executable called `name` on the instance's `PATH`, or where the vendors'
    /// installers put theirs.
    fn find(&self, name: &str) -> Option<PathBuf> {
        let path = self.var("PATH").unwrap_or_default();
        let local = self
            .var("HOME")
            .map(|home| PathBuf::from(home).join(".local/bin"));
        std::env::split_paths(&path)
            .chain(local)
            .map(|dir| dir.join(name))
            .find(|candidate| executable(candidate).is_some())
    }

    async fn ask(&self, program: &Path, args: &[&str]) -> Option<String> {
        ask(self.processes, self.env, self.cwd, program, args).await
    }
}

/// What a read-only question to a package manager printed, if it answered.
async fn ask(
    processes: &Supervisor,
    env: &[(String, String)],
    cwd: &Path,
    program: &Path,
    args: &[&str],
) -> Option<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(env.iter().cloned())
        .current_dir(cwd)
        .stdin(Stdio::null());
    let (status, output) = tokio::time::timeout(PROBE_TIMEOUT, run(processes, command, true))
        .await
        .ok()?
        .ok()?;
    status
        .success()
        .then(|| String::from_utf8(output).ok())
        .flatten()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Codex,
    Claude,
}

impl Provider {
    fn package(self) -> &'static str {
        match self {
            Provider::Codex => "@openai/codex",
            Provider::Claude => "@anthropic-ai/claude-code",
        }
    }

    /// Both the command's name and the mise registry tool.
    fn command(self) -> &'static str {
        match self {
            Provider::Codex => "codex",
            Provider::Claude => "claude",
        }
    }
}

/// What updates an installation. Holds nothing an update changes, so that the same installation
/// compares equal before and after.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Updater {
    Npm {
        prefix: PathBuf,
        package: &'static str,
        node: PathBuf,
        npm: PathBuf,
    },
    /// The CLI's own `update`.
    Native {
        command: PathBuf,
        /// Standalone Codex finds the installation it updates through `CODEX_HOME`.
        codex_home: Option<PathBuf>,
    },
    Homebrew {
        brew: PathBuf,
        cask: bool,
        name: String,
        /// For `brew info`, which mirrors and API settings can change.
        env: Vec<(String, String)>,
    },
    Mise {
        mise: PathBuf,
        tool: &'static str,
        /// The name the tool is configured by, which may be a backend's (`npm:<package>`).
        configured: String,
        /// Mise reads its config from the instance's environment.
        env: Vec<(String, String)>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Installation {
    id: String,
    updater: Updater,
}

impl Installation {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    /// `None` when the installation is to be updated by hand.
    pub(super) async fn resolve(driver: &str, cx: &Context<'_>) -> Option<Self> {
        let provider = match driver {
            "codex" => Provider::Codex,
            "claudeAgent" => Provider::Claude,
            _ => return None,
        };
        let real = executable(cx.binary)?;
        let command = std::path::absolute(cx.binary).ok()?;
        let updater = updater(provider, cx, &command, &real).await?;
        Some(Self {
            id: identity(&updater),
            updater,
        })
    }

    pub(super) fn is_npm(&self) -> bool {
        matches!(self.updater, Updater::Npm { .. })
    }

    /// For messages.
    pub(super) fn installer(&self) -> &'static str {
        match self.updater {
            Updater::Npm { .. } => "npm",
            Updater::Native { .. } => "the CLI's own updater",
            Updater::Homebrew { .. } => "Homebrew",
            Updater::Mise { .. } => "mise",
        }
    }

    pub(super) fn update_command(&self, cwd: &Path) -> Command {
        let mut command = match &self.updater {
            Updater::Npm {
                prefix,
                package,
                node,
                npm,
            } => {
                let mut command = npm_command(node, npm, prefix, "install");
                command
                    .arg(format!("--allow-scripts={package}"))
                    .arg(format!("{package}@latest"));
                command
            }
            Updater::Native {
                command: binary,
                codex_home,
            } => {
                let mut command = Command::new(binary);
                command.arg("update");
                if let Some(home) = codex_home {
                    command.env("CODEX_HOME", home);
                }
                command
            }
            Updater::Homebrew {
                brew, cask, name, ..
            } => {
                let mut command = Command::new(brew);
                command.args(brew_upgrade(*cask, name));
                command
            }
            Updater::Mise {
                mise,
                configured,
                env,
                ..
            } => {
                let mut command = Command::new(mise);
                command
                    .args(["upgrade", configured])
                    .envs(env.iter().cloned())
                    .current_dir(cwd);
                command
            }
        };
        command.stdin(Stdio::null());
        command
    }

    /// `ServerProvider.versionAdvisory.updateCommand`.
    pub(super) fn display_command(&self) -> Option<String> {
        match &self.updater {
            Updater::Npm { .. } => {
                // npm runs in its prefix, whatever the server runs in.
                let command = self.update_command(Path::new(""));
                let command = command.as_std();
                std::iter::once(command.get_program())
                    .chain(command.get_args())
                    .map(|arg| Some(quoted(arg.to_str()?)))
                    .collect::<Option<Vec<_>>>()
                    .map(|args| args.join(" "))
            }
            Updater::Native { command, .. } => {
                let command = command.to_str()?;
                let safe = command
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_./:@=-".contains(c));
                let command = if safe {
                    command.to_owned()
                } else {
                    quoted(command)
                };
                Some(format!("{command} update"))
            }
            Updater::Homebrew { cask, name, .. } => {
                Some(format!("brew {}", brew_upgrade(*cask, name).join(" ")))
            }
            Updater::Mise { configured, .. } => Some(format!("mise upgrade {configured}")),
        }
    }

    /// The release an update would install, as the installer itself sees it.
    pub(super) async fn latest(
        &self,
        processes: &Supervisor,
        sources: &ReleaseSources,
        cwd: &Path,
        current: &Version,
    ) -> Option<Version> {
        match &self.updater {
            Updater::Npm {
                prefix,
                package,
                node,
                npm,
            } => {
                let command = npm_command(node, npm, prefix, "outdated");
                npm_latest(processes, command, package, current).await
            }
            Updater::Native {
                codex_home: Some(_),
                ..
            } => {
                let release: Value =
                    serde_json::from_str(&fetch(&sources.codex_url).await?).ok()?;
                release_number(release["tag_name"].as_str()?.strip_prefix("rust-v")?)
            }
            Updater::Native { .. } => {
                let url = format!("{}/{}", sources.claude_url, claude_channel(sources));
                release_number(fetch(&url).await?.trim())
            }
            Updater::Homebrew {
                brew,
                cask,
                name,
                env,
            } => {
                let args = ["info", "--json=v2", name];
                let info = ask(processes, env, cwd, brew, &args).await?;
                let info: Value = serde_json::from_str(&info).ok()?;
                let latest = if *cask {
                    info["casks"][0]["version"].as_str()?.split(',').next()
                } else {
                    info["formulae"][0]["versions"]["stable"].as_str()
                };
                version(latest)
            }
            Updater::Mise {
                mise, tool, env, ..
            } => {
                // Settings such as `minimum_release_age` can hold mise behind the registry.
                let latest = ask(processes, env, cwd, mise, &["latest", tool]).await?;
                version(Some(latest.trim()))
            }
        }
    }
}

/// npm, run in the prefix it is asked about.
fn npm_command(node: &Path, npm: &Path, prefix: &Path, operation: &str) -> Command {
    let mut command = Command::new(node);
    command
        .arg(npm)
        .args([operation, "-g", "--prefix"])
        .arg(prefix)
        .current_dir(prefix)
        .stdin(Stdio::null());
    command
}

fn brew_upgrade(cask: bool, name: &str) -> Vec<&str> {
    let mut args = vec!["upgrade"];
    if cask {
        args.push("--cask");
    }
    args.push(name);
    args
}

async fn npm_latest(
    processes: &Supervisor,
    mut command: Command,
    package: &str,
    current: &Version,
) -> Option<Version> {
    command.args([
        "--json",
        package,
        "--fetch-retries=0",
        "--fetch-timeout=5000",
    ]);
    let (status, output) =
        tokio::time::timeout(Duration::from_secs(8), run(processes, command, true))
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
    let release = packages.get(package)?;
    if packages.contains_key("error") {
        return None;
    }
    version(release["latest"].as_str())
}

async fn updater(
    provider: Provider,
    cx: &Context<'_>,
    command: &Path,
    real: &Path,
) -> Option<Updater> {
    let paths = [command.to_str()?, real.to_str()?];
    match mise(provider, cx, command, real).await {
        Mise::Upgrade(updater) => return Some(updater),
        Mise::Manual => return None,
        Mise::NotOwned => {}
    }
    // After mise: a shim of a Nix-installed mise resolves into the store, which is read-only.
    if paths.iter().any(|path| path.starts_with("/nix/store/")) || macports(cx, command, real).await
    {
        return None;
    }
    let native = match provider {
        Provider::Codex => {
            // The home the executable belongs to, whatever account or overlay an instance uses.
            let home = standalone_home(paths[1]).or_else(|| standalone_home(paths[0]));
            home.map(|home| Updater::Native {
                command: command.to_owned(),
                codex_home: Some(home),
            })
        }
        Provider::Claude => paths
            .iter()
            .map(|path| path.to_lowercase())
            .any(|path| {
                path.ends_with("/.local/bin/claude.exe")
                    || path.contains("/.local/share/claude/")
                    || path.contains("/claude/versions/")
            })
            .then(|| Updater::Native {
                command: command.to_owned(),
                codex_home: None,
            }),
    };
    let npm_prefix = npm_global_prefix(paths[1], provider.package());
    // A native-looking launcher can still delegate to an npm-owned install.
    if native.is_some() && npm_prefix.is_none() {
        return native;
    }
    // Package managers T3 asks before npm and Homebrew, and Kiln does not drive.
    if paths.iter().any(|path| other_package_manager(path)) || volta(provider, command, real) {
        return None;
    }
    // npm's proof outranks a containing Homebrew keg: Homebrew Node's globals are npm's.
    if let Some(prefix) = npm_prefix {
        return npm(provider, Path::new(prefix), real);
    }
    homebrew(cx, paths[1]).await
}

enum Mise {
    Upgrade(Updater),
    /// Mise's, but not safely upgradable.
    Manual,
    NotOwned,
}

#[derive(Deserialize)]
struct MiseInstall {
    install_path: String,
    requested_version: Option<String>,
    active: Option<bool>,
}

/// Upgrades need the active `latest` install of the provider's mise tool, run through a shim or
/// through the `latest` link `mise upgrade` moves; any other path would keep running the old one.
async fn mise(provider: Provider, cx: &Context<'_>, command: &Path, real: &Path) -> Mise {
    // A shim or command wrapper is a link to mise itself, wherever mise keeps its data.
    let shim = real.file_name().is_some_and(|name| name == "mise");
    let looks_mise =
        shim || mise_path(cx, command) || mise_path(cx, real) || mise_wrapper_script(real);
    let not_owned = || {
        if looks_mise {
            Mise::Manual
        } else {
            Mise::NotOwned
        }
    };
    let tool = provider.command();
    // A shim runs whatever mise resolves for its own name, which must be the provider's tool.
    if shim && command.file_name().is_none_or(|name| name != tool) {
        return Mise::Manual;
    }
    let Some(mise) = cx.find("mise").or_else(|| shim.then(|| real.to_owned())) else {
        return not_owned();
    };
    // Asked even off mise's usual paths, since `MISE_DATA_DIR` can put installs anywhere.
    let which = cx.ask(&mise, &["which", tool]).await;
    let which = which
        .map(|path| path.trim().to_owned())
        .filter(|path| !path.is_empty())
        .map(|path| real_path(Path::new(&path)));
    let binary = match (shim, &which) {
        (false, _) => real.to_owned(),
        (true, Some(which)) => which.clone(),
        (true, None) => return Mise::Manual,
    };
    let runs_binary = which.as_ref() == Some(&binary);
    let Some(listing) = cx.ask(&mise, &["ls", "--json", "--installed", tool]).await else {
        return if runs_binary {
            Mise::Manual
        } else {
            not_owned()
        };
    };
    // An inactive or shadowed install is still mise's, even when `mise which` runs another.
    let owning: Vec<MiseInstall> = mise_installs(&listing, tool)
        .into_iter()
        .filter(|install| {
            let dir = real_path(Path::new(&install.install_path));
            binary != dir && binary.starts_with(dir)
        })
        .collect();
    // `mise which` also resolves other tools' binaries, such as npm globals under mise's Node.
    if owning.is_empty() {
        return not_owned();
    }
    let latest = owning.into_iter().find(|install| {
        install.active == Some(true) && install.requested_version.as_deref() == Some("latest")
    });
    let Some(install) = latest.filter(|_| runs_binary) else {
        return Mise::Manual;
    };
    if !shim {
        let Some(tool_dir) = Path::new(&install.install_path).parent() else {
            return Mise::Manual;
        };
        let links = [tool_dir.to_owned(), real_path(tool_dir)];
        if !links
            .iter()
            .any(|dir| command.starts_with(dir.join("latest")))
        {
            return Mise::Manual;
        }
    }
    // `mise upgrade <short name>` skips a tool configured by its backend name.
    let configured = cx.ask(&mise, &["ls", "--json", "--installed"]).await;
    let configured = configured
        .and_then(|all| serde_json::from_str::<serde_json::Map<String, Value>>(&all).ok())
        .and_then(|all| {
            all.into_iter().find_map(|(name, installs)| {
                let installs: Vec<MiseInstall> = serde_json::from_value(installs).ok()?;
                installs
                    .iter()
                    .any(|other| other.install_path == install.install_path)
                    .then_some(name)
            })
        })
        .unwrap_or_else(|| tool.to_owned());
    // A name mise would read as an option is no name.
    if configured.starts_with('-') {
        return Mise::Manual;
    }
    Mise::Upgrade(Updater::Mise {
        mise,
        tool,
        configured,
        env: cx.env.to_vec(),
    })
}

/// What `mise ls --json --installed <tool>` lists, refusing any other tool's.
fn mise_installs(listing: &str, tool: &str) -> Vec<MiseInstall> {
    let installs = match serde_json::from_str::<Value>(listing) {
        Ok(Value::Object(mut by_tool)) if by_tool.keys().all(|name| name == tool) => {
            by_tool.remove(tool).unwrap_or_default()
        }
        Ok(installs @ Value::Array(_)) => installs,
        _ => return Vec::new(),
    };
    serde_json::from_value(installs).unwrap_or_default()
}

/// Paths mise owns. npm globals under mise's own Node belong to npm, which proves their prefix.
fn mise_path(cx: &Context<'_>, path: &Path) -> bool {
    let text = path.to_string_lossy().to_lowercase();
    let root = |name: &str, child: &str| {
        let root = cx.var(name).filter(|root| !root.is_empty())?;
        Some(PathBuf::from(root.to_string_lossy().to_lowercase()).join(child))
    };
    let path = Path::new(&text);
    let installs = [
        root("MISE_DATA_DIR", "installs"),
        root("MISE_DATA_DIR", "i"),
        root("MISE_SYSTEM_DATA_DIR", "installs"),
        root("MISE_INSTALLS_DIR", ""),
        root("MISE_INSTALL_STORE_DIR", ""),
        root("MISE_SYSTEM_INSTALLS_DIR", ""),
    ];
    let others = [
        root("MISE_DATA_DIR", "shims"),
        root("MISE_DATA_DIR", "command-wrappers"),
        root("MISE_SYSTEM_DATA_DIR", "shims"),
    ];
    (text.contains("/mise/installs/") && !text.contains("/mise/installs/node/"))
        || text.contains("/mise/shims/")
        || text.contains("/mise/command-wrappers/")
        || installs
            .iter()
            .flatten()
            .any(|root| path.starts_with(root) && !path.starts_with(root.join("node")))
        || others.iter().flatten().any(|root| path.starts_with(root))
}

fn wrapper_script(path: &Path) -> String {
    let small = path
        .metadata()
        .is_ok_and(|metadata| metadata.len() <= WRAPPER_SCRIPT_MAX_BYTES);
    small
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
        .unwrap_or_default()
}

fn mise_wrapper_script(path: &Path) -> bool {
    let script = wrapper_script(path);
    script.starts_with("#!")
        && Regex::new(r"\bmise\s+(?:x|exec)\b")
            .expect("a fixed pattern")
            .is_match(&script)
}

/// MacPorts prefixes are root-owned, so neither npm nor a native updater can upgrade there.
async fn macports(cx: &Context<'_>, command: &Path, real: &Path) -> bool {
    let paths = [command, real];
    let prefixes: std::collections::BTreeSet<&Path> = paths
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|dir| dir.join("bin/port").exists())
        .collect();
    for prefix in prefixes {
        let mut args = vec!["provides"];
        args.extend(
            paths
                .iter()
                .filter(|path| path.starts_with(prefix))
                .filter_map(|path| path.to_str()),
        );
        // A failed registry lookup is no proof that the files are free to update.
        match cx.ask(&prefix.join("bin/port"), &args).await {
            Some(answer) if !answer.contains("is provided by: ") => {}
            _ => return true,
        }
    }
    false
}

/// The home of a standalone Codex, whose releases are under `<home>/packages/standalone/`.
fn standalone_home(path: &str) -> Option<PathBuf> {
    // ASCII lowercasing keeps every index.
    let end = path.to_ascii_lowercase().rfind("/packages/standalone/")?;
    Some(PathBuf::from(if end == 0 { "/" } else { &path[..end] }))
}

fn other_package_manager(path: &str) -> bool {
    let path = path.to_lowercase();
    [
        // Vite+, Bun.
        "/.vite-plus/bin/",
        "/.local/share/vite-plus/bin/",
        "/.bun/bin/",
        // pnpm.
        "/.local/share/pnpm/",
        "/library/pnpm/",
        "/local/share/pnpm/",
        "/pnpm/global/",
        // Yarn.
        "/yarn/global/node_modules/",
        "/yarn/data/global/node_modules/",
    ]
    .iter()
    .any(|owned| path.contains(owned))
}

/// Volta's bin entries only name its shim; the package image proves ownership.
fn volta(provider: Provider, command: &Path, real: &Path) -> bool {
    let Some(home) = command.parent().and_then(Path::parent) else {
        return false;
    };
    home.join("tools/image/packages")
        .join(provider.package())
        .exists()
        && (real.file_name().is_some_and(|name| name == "volta-shim")
            || wrapper_script(real).trim_end()
                == "#!/bin/bash\nvolta run \"$(basename $0)\" \"$@\"")
}

fn npm_global_prefix<'a>(real: &'a str, package: &str) -> Option<&'a str> {
    let lower = real.to_ascii_lowercase();
    let end = lower.rfind(&format!("/lib/node_modules/{package}/"))?;
    let prefix = &lower[..end];
    if prefix.contains("/node_modules/") {
        return None;
    }
    // Mise's tool layouts resemble npm globals; only those under its Node are npm's.
    if let Some((_, install)) = prefix.rsplit_once("/mise/installs/")
        && let Some((tool, version)) = install.split_once('/')
        && tool != "node"
        && !version.contains('/')
    {
        return None;
    }
    Some(if end == 0 { "/" } else { &real[..end] })
}

fn npm(provider: Provider, prefix: &Path, real: &Path) -> Option<Updater> {
    let (package, command) = (provider.package(), provider.command());
    let dir = prefix.join("lib/node_modules").join(package);
    if package_bin(&dir, package, command).as_deref() != Some(real)
        || executable(&prefix.join("bin").join(command)).as_deref() != Some(real)
    {
        return None;
    }
    let (node, npm) = npm_in(&prefix.join("bin")).or_else(|| {
        let launcher = locate("npm")?;
        npm_in(launcher.parent()?)
    })?;
    Some(Updater::Npm {
        prefix: prefix.to_owned(),
        package,
        node,
        npm,
    })
}

/// `brew upgrade`, once the keg's prefix is confirmed by a `brew` that calls it its own.
async fn homebrew(cx: &Context<'_>, real: &str) -> Option<Updater> {
    let keg = Regex::new(r"(?i)^(.*)/(cellar|caskroom)/([^/]+)/[^/]+/").expect("a fixed pattern");
    let keg = keg.captures(real)?;
    let (prefix, name) = (&keg[1], keg[3].to_owned());
    // A server started from a desktop may lack Homebrew on `PATH`.
    let own = Path::new(prefix).join("bin/brew");
    let brew = if own.exists() { own } else { cx.find("brew")? };
    let answer = cx.ask(&brew, &["--prefix"]).await?;
    let answer = real_path(Path::new(answer.trim()));
    if !answer.to_str()?.eq_ignore_ascii_case(prefix) || name.starts_with('-') {
        return None;
    }
    Some(Updater::Homebrew {
        brew,
        cask: keg[2].eq_ignore_ascii_case("caskroom"),
        name,
        env: cx.env.to_vec(),
    })
}

/// Names the installation, so that instances sharing it share an update and its progress.
fn identity(updater: &Updater) -> String {
    let mut digest = Sha256::new();
    let mut add = |part: &[u8]| {
        digest.update(part);
        digest.update([0]);
    };
    match updater {
        Updater::Npm {
            prefix, package, ..
        } => {
            add(prefix.as_os_str().as_encoded_bytes());
            add(package.as_bytes());
        }
        Updater::Native {
            command,
            codex_home,
        } => {
            add(b"native");
            add(command.as_os_str().as_encoded_bytes());
            if let Some(home) = codex_home {
                add(home.as_os_str().as_encoded_bytes());
            }
        }
        Updater::Homebrew {
            brew, cask, name, ..
        } => {
            add(b"homebrew");
            add(brew.as_os_str().as_encoded_bytes());
            add(&[u8::from(*cask)]);
            add(name.as_bytes());
        }
        Updater::Mise {
            mise, configured, ..
        } => {
            add(b"mise");
            add(mise.as_os_str().as_encoded_bytes());
            add(configured.as_bytes());
        }
    }
    hex::encode(digest.finalize())
}

/// The channel `claude update` follows: the last one a settings file names.
fn claude_channel(sources: &ReleaseSources) -> &'static str {
    let managed = &sources.claude_managed_dir;
    let mut drop_ins: Vec<PathBuf> = std::fs::read_dir(managed.join("managed-settings.d"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().and_then(|name| name.to_str());
            name.is_some_and(|name| name.ends_with(".json") && !name.starts_with('.'))
        })
        .collect();
    drop_ins.sort();
    [
        sources.claude_config_dir.join("settings.json"),
        managed.join("managed-settings.json"),
    ]
    .into_iter()
    .chain(drop_ins)
    .filter_map(|path| {
        let text = strip_lenient_json(&std::fs::read_to_string(path).ok()?);
        let settings: Value = serde_json::from_str(&text).ok()?;
        match settings["autoUpdatesChannel"].as_str()? {
            "latest" => Some("latest"),
            "stable" => Some("stable"),
            _ => None,
        }
    })
    .next_back()
    .unwrap_or("latest")
}

async fn fetch(url: &str) -> Option<String> {
    let request = reqwest::Client::new().get(url).timeout(RELEASE_TIMEOUT);
    request
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .await
        .ok()
}

/// A release channel names plain `X.Y.Z` releases.
fn release_number(raw: &str) -> Option<Version> {
    version(Some(raw)).filter(|version| version.pre.is_empty() && version.build.is_empty())
}

pub(super) fn version(raw: Option<&str>) -> Option<Version> {
    Version::parse(raw?.trim_start_matches('v')).ok()
}

fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

fn real_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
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

/// Keeps only a small reply on stdout, and only when asked: installer output can contain local
/// paths or registry credentials and is never sent to readers.
pub(super) async fn run(
    processes: &Supervisor,
    mut command: Command,
    capture: bool,
) -> io::Result<(std::process::ExitStatus, Vec<u8>)> {
    command.stderr(Stdio::null()).stdout(if capture {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut process = processes.spawn(&mut command)?;
    let child = process.child();
    async fn read(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
        let mut output = Vec::new();
        if let Some(mut pipe) = pipe {
            (&mut pipe)
                .take(PROBE_MAX_BYTES)
                .read_to_end(&mut output)
                .await?;
            tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
        }
        Ok(output)
    }
    let stdout = child.stdout.take();
    tokio::try_join!(child.wait(), read(stdout))
}
