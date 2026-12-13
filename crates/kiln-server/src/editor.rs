//! Discover and launch the host's supported editors without a shell.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::editor::{
    EDITORS, Editor, EditorId, LaunchEditorInput, LaunchStyle, LauncherError,
};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::rpc::{Registry, RpcError};

mod discovery;
pub(crate) use discovery::EditorDiscovery;
pub use discovery::SshHost;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorPlatform {
    Mac,
    Linux,
}

#[derive(Clone)]
pub struct EditorHost {
    platform: EditorPlatform,
    env: BTreeMap<OsString, OsString>,
    home: PathBuf,
    /// Application bundle roots on macOS and system executable directories on Linux.
    roots: Vec<PathBuf>,
}

impl std::fmt::Debug for EditorHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EditorHost")
            .field("platform", &self.platform)
            .finish_non_exhaustive()
    }
}

struct ResolvedCommand {
    path: PathBuf,
    /// T3 reports the bare name for the first PATH match.
    name: String,
}

impl EditorHost {
    pub fn new<K: Into<OsString>, V: Into<OsString>>(
        platform: EditorPlatform,
        env: impl IntoIterator<Item = (K, V)>,
        home: PathBuf,
        roots: Vec<PathBuf>,
    ) -> Self {
        Self {
            platform,
            env: env
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
            home,
            roots,
        }
    }

    pub(crate) fn system() -> Self {
        let (platform, roots): (_, &[_]) = if cfg!(target_os = "macos") {
            (EditorPlatform::Mac, &["/Applications"])
        } else {
            (
                EditorPlatform::Linux,
                &["/usr/local/bin", "/usr/bin", "/snap/bin"],
            )
        };
        Self::new(
            platform,
            std::env::vars_os(),
            crate::user_home(),
            roots.iter().map(PathBuf::from).collect(),
        )
    }

    pub(crate) async fn available_editors(&self) -> Vec<EditorId> {
        futures::future::join_all(
            EDITORS
                .iter()
                .map(|editor| async { self.resolve(editor).await.map(|_| editor.id) }),
        )
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    async fn resolve(&self, editor: &Editor) -> Option<ResolvedCommand> {
        let mut tested = HashSet::new();
        for candidate in self.candidates(editor) {
            let from_path = candidate.components().count() == 1;
            let paths = if from_path {
                self.env
                    .get(OsStr::new("PATH"))
                    .into_iter()
                    .flat_map(std::env::split_paths)
                    .map(|dir| dir.join(&candidate))
                    .collect()
            } else {
                vec![candidate.clone()]
            };
            for (index, path) in paths
                .into_iter()
                .filter(|path| executable(path))
                .enumerate()
            {
                let probe = candidate.file_name() == Some(OsStr::new("zed"));
                if !tested.insert(path.clone()) || (probe && !self.is_zed(&path).await) {
                    continue;
                }
                let name = if from_path && index == 0 {
                    &candidate
                } else {
                    &path
                };
                return Some(ResolvedCommand {
                    name: name.to_string_lossy().into_owned(),
                    path: std::path::absolute(path).ok()?,
                });
            }
        }
        None
    }

    fn candidates(&self, editor: &Editor) -> Vec<PathBuf> {
        let mut candidates = Vec::new();
        let primary = editor.commands[0];
        let zed = editor.id == EditorId::Zed;
        if self.platform == EditorPlatform::Linux {
            let user_bin = self.home.join(".local/bin");
            let dirs = || std::iter::once(&user_bin).chain(&self.roots);
            let names = if zed {
                ["zeditor", "zed"].as_slice()
            } else {
                editor.commands
            };
            for name in names {
                candidates.push(PathBuf::from(name));
                candidates.extend(dirs().map(|dir| dir.join(name)));
            }
            return candidates;
        }

        if !zed {
            candidates.push(PathBuf::from(primary));
        }
        let user_apps = self.home.join("Applications");
        for root in std::iter::once(&user_apps).chain(&self.roots) {
            let mut bundles = vec![root.join(format!("{}.app", editor.mac_bundle))];
            let mut versioned: Vec<_> = std::fs::read_dir(root)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| is_versioned_bundle(&entry.file_name(), editor.mac_bundle))
                .map(|entry| entry.path())
                .collect();
            versioned.sort();
            bundles.extend(versioned);
            for bundle in bundles {
                if zed {
                    candidates.push(bundle.join("Contents/MacOS/cli"));
                } else {
                    let bin = bundle.join("Contents/Resources/app/bin");
                    candidates.push(bin.join(primary));
                    if primary != "code" {
                        candidates.push(bin.join("code"));
                    }
                }
            }
        }
        if zed {
            candidates.extend(editor.commands.iter().map(PathBuf::from));
        }
        candidates
    }

    async fn is_zed(&self, path: &Path) -> bool {
        let mut command = self.command(path);
        command.arg("--version");
        self.probe_output(command)
            .await
            .is_some_and(|stdout| stdout.starts_with(b"Zed"))
    }

    fn command(&self, executable: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(executable);
        command
            .env_clear()
            .envs(&self.env)
            .env_remove("ELECTRON_RUN_AS_NODE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if ["APPIMAGE", "APPDIR"]
            .iter()
            .any(|key| self.env.contains_key(OsStr::new(key)))
        {
            for key in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
                command.env_remove(key);
            }
        }
        command
    }

    async fn probe_output(&self, mut command: Command) -> Option<Vec<u8>> {
        command.kill_on_drop(true).stdout(Stdio::piped());
        let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
            .await
            .ok()?
            .ok()?;
        output.status.success().then_some(output.stdout)
    }

    async fn graphical_session(&self) -> Vec<(String, String)> {
        if self.platform != EditorPlatform::Linux
            || ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|key| {
                self.env
                    .get(OsStr::new(key))
                    .is_some_and(|value| !value.is_empty())
            })
        {
            return Vec::new();
        }
        let mut command = self.command("busctl");
        command.args([
            "--user",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Environment",
        ]);
        let data = self.probe_output(command).await;
        data.as_deref()
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
            .and_then(|value| value["data"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|line| line.as_str()?.split_once('='))
            .filter(|(key, _)| ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"].contains(key))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    async fn launch(&self, input: LaunchEditorInput) -> Result<(), LauncherError> {
        let editor = input.editor.supported().ok_or(LauncherError::Unsupported {
            editor: input.editor,
        })?;
        let command = self
            .resolve(editor)
            .await
            .ok_or_else(|| LauncherError::CommandNotFound {
                editor: input.editor,
                command: editor.commands[0].to_owned(),
            })?;
        let target = input.cwd.strip_prefix("~/").map_or_else(
            || input.cwd.clone(),
            |rest| {
                self.home
                    .join(rest.trim_start_matches('/'))
                    .to_string_lossy()
                    .into_owned()
            },
        );
        let args = editor_args(editor.style, target, &input);
        let mut process = self.command(&command.path);
        process.args(&args).envs(self.graphical_session().await);
        // SAFETY: setsid is async-signal-safe and is called in the child before exec.
        unsafe {
            process.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = process.spawn().map_err(|error| {
            let detail = args.iter().position(|arg| arg.contains('\0')).map_or_else(
                || error.to_string(),
                |index| format!("Argument {} contains a NUL character", index + 1),
            );
            LauncherError::Spawn {
                editor: input.editor,
                target: input.cwd,
                command: command.name,
                args,
                cause: Box::new(json!({
                    "name": "PlatformError",
                    "message": format!("ChildProcess.spawn: {detail}"),
                })),
            }
        })?;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(())
    }
}

fn executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: path is a NUL-terminated string valid for the duration of the call.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

fn is_versioned_bundle(filename: &OsStr, name: &str) -> bool {
    filename
        .to_str()
        .and_then(|filename| {
            filename
                .strip_prefix(name)?
                .strip_prefix(' ')?
                .strip_suffix(".app")
        })
        .is_some_and(|version| {
            version.starts_with(|c: char| c.is_ascii_digit())
                && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
}

fn editor_args(style: LaunchStyle, mut target: String, input: &LaunchEditorInput) -> Vec<String> {
    // Relative filenames beginning with a dash must stay paths in the editor CLI.
    if target.starts_with('-') {
        target.insert_str(0, "./");
    }
    let existing = Path::new(&target);
    if style == LaunchStyle::Goto && existing.is_dir() {
        return vec!["--new-window".into(), target];
    }
    let positioned = match &input.position {
        Some(position) if !target.split(':').skip(1).any(numeric) => position
            .line
            .map(|line| {
                let mut positioned = format!("{target}:{line}");
                if let Some(column) = position.column {
                    positioned.push_str(&format!(":{column}"));
                }
                positioned
            })
            .filter(|path| style == LaunchStyle::Goto || !Path::new(path).exists()),
        None if !existing.exists() && has_position_suffix(&target) => Some(target.clone()),
        _ => None,
    };
    match (style, positioned) {
        (LaunchStyle::Goto, Some(path)) => vec!["--goto".into(), path],
        (_, Some(path)) => vec![path],
        (_, None) => vec![target],
    }
}

fn numeric(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit())
}

fn has_position_suffix(path: &str) -> bool {
    path.rsplit_once(':')
        .is_some_and(|(path, line)| !path.is_empty() && numeric(line))
}

pub(crate) fn register(registry: &mut Registry, host: Arc<EditorHost>) {
    registry.register_unary(
        "shell.openInEditor",
        AuthScope::OrchestrationOperate,
        move |_, input| {
            let host = host.clone();
            async move {
                host.launch(input).await.map_err(|error| {
                    RpcError::Fail(serde_json::to_value(error).expect("a launcher error encodes"))
                })
            }
        },
    );
}
