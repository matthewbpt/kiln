//! The user's login-shell environment, read once at startup.
//!
//! An app launched from Finder, the Dock, Spotlight or a `.desktop` launcher inherits launchd's (or
//! the session manager's) minimal environment: `PATH=/usr/bin:/bin:/usr/sbin:/sbin`, so provider
//! CLIs in `~/.local/bin`, Homebrew, nvm, mise… aren't found. Like T3 Code (`fixPath` in
//! `apps/server/src/os-jank.ts`, `DesktopShellEnvironment.ts` in the desktop app, helpers in
//! `packages/shared/src/shell.ts`) we run the user's shell as `<shell> -ilc <capture>`, read the
//! values it prints between markers and merge them into our own environment:
//!
//! - shells tried in order: `$SHELL`, the account's login shell, then `/bin/zsh` (macOS) or
//!   `/bin/bash` (Linux), until one prints a `PATH`;
//! - each gets 5 s; the first that times out is retried once with 20 s;
//! - on macOS, when no shell answered, `launchctl getenv PATH` stands in;
//! - the shell's `PATH` goes first, then the inherited entries not already in it;
//! - a few variables replace ours, most only fill in when we have none (see [`resolve`]).
//!
//! T3 always runs it on macOS and Linux, from a terminal too; so do we. The desktop app's cache of
//! the last answer and its background retries are not copied: we block startup for the one probe.
//!
//! [`resolve`] is pure apart from the runner it is given, so the parsing, merging and fallback are
//! tested without a real shell; [`hydrate_process_environment`] wires it to real processes.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The variables asked of the login shell (T3 desktop's `LOGIN_SHELL_ENV_NAMES` without its own
/// `T3CODE_*` settings, plus the server's `FNM_MULTISHELL_PATH`).
pub const LOGIN_SHELL_ENV_NAMES: &[&str] = &[
    "PATH",
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "SSH_AUTH_SOCK",
    "HOMEBREW_PREFIX",
    "HOMEBREW_CELLAR",
    "HOMEBREW_REPOSITORY",
    "XDG_CONFIG_HOME",
    "XDG_CURRENT_DESKTOP",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_TYPE",
    "WAYLAND_DISPLAY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "__MISE_DIFF",
    "FNM_MULTISHELL_PATH",
    "JAVA_HOME",
    "PNPM_HOME",
    "AZURE_CONFIG_DIR",
    "GH_CONFIG_DIR",
    "GLAB_CONFIG_DIR",
];

/// The shell's value replaces ours.
const SHELL_PREFERRED: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_TYPE",
    "__MISE_DIFF",
    "FNM_MULTISHELL_PATH",
];

/// The shell's value is used only when we have none.
const FILL_IF_MISSING: &[&str] = &[
    "SSH_AUTH_SOCK",
    "DISPLAY",
    "HOMEBREW_PREFIX",
    "HOMEBREW_CELLAR",
    "HOMEBREW_REPOSITORY",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "WAYLAND_DISPLAY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "JAVA_HOME",
    "PNPM_HOME",
    "AZURE_CONFIG_DIR",
    "GH_CONFIG_DIR",
    "GLAB_CONFIG_DIR",
];

const ANDROID_SDK_NAMES: &[&str] = &["ANDROID_HOME", "ANDROID_SDK_ROOT"];
const LOCALE_NAMES: &[&str] = &["LANG", "LC_ALL", "LC_CTYPE"];
const FALLBACK_LC_CTYPE: &str = "en_US.UTF-8";

pub const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);
pub const SLOW_LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(20);
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(2);
const LAUNCHCTL: &str = "/bin/launchctl";

/// Shells whose DEBUG trap could echo the markers (cleared first), and that take `$(…)`.
const DEBUG_TRAP_SHELLS: &[&str] = &["bash", "zsh", "sh", "ksh", "ksh93"];
const POSIX_SHELLS: &[&str] = &["bash", "zsh", "sh", "ksh", "ksh93", "dash", "ash"];
/// Finds `printenv` even when the profile left it off PATH; `$1` is the PATH we inherited.
const PRINTENV_LOOKUP: &str = "/bin/sh -c 'command -v printenv || { [ -n \"$1\" ] && PATH=\"$1\" command -v printenv; } || printf %s /usr/bin/printenv' kiln";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else {
            Platform::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    TimedOut,
    Failed(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::TimedOut => f.write_str("timed out"),
            ProbeError::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Runs `program args…` and returns its stdout, or fails / times out.
pub type Runner<'a> = dyn FnMut(&str, &[String], Duration) -> Result<String, ProbeError> + 'a;

/// Where the PATH came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    LoginShell(String),
    Launchctl,
    /// Nothing answered; the inherited environment is kept.
    Inherited,
    /// Not macOS or Linux: nothing was tried.
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Variables to set, by name.
    pub patch: BTreeMap<String, String>,
    pub source: Source,
    /// Probes that failed on the way (logged by the caller).
    pub warnings: Vec<String>,
}

fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(|v| v.trim()).filter(|v| !v.is_empty())
}

/// `$SHELL`, the account's login shell, then the platform default; each once.
pub fn shell_candidates(
    platform: Platform,
    shell: Option<&str>,
    user_shell: Option<&str>,
) -> Vec<String> {
    let fallback = match platform {
        Platform::MacOs => Some("/bin/zsh"),
        Platform::Linux => Some("/bin/bash"),
        Platform::Other => None,
    };
    let mut out: Vec<String> = Vec::new();
    for candidate in [shell, user_shell, fallback].into_iter().flatten() {
        let candidate = candidate.trim();
        if !candidate.is_empty() && !out.iter().any(|c| c == candidate) {
            out.push(candidate.to_string());
        }
    }
    out
}

fn start_marker(name: &str) -> String {
    format!("__KILN_ENV_{name}_START__")
}

fn end_marker(name: &str) -> String {
    format!("__KILN_ENV_{name}_END__")
}

/// The script given to `<shell> -ilc`: prints each variable between markers (T3's
/// `buildEnvironmentCaptureCommand`, without its Nushell variant). `inherited_path` is our own
/// PATH, where `printenv` is looked for if the profile dropped it.
pub fn capture_command(shell: &str, names: &[&str], inherited_path: &str) -> String {
    let executable = Path::new(shell)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let (assignment, or_else) = if executable == "fish" {
        ("set -l __KILN_PRINTENV (", "; or ")
    } else {
        ("__KILN_PRINTENV=$(", " || ")
    };
    let supports_fallback = executable == "fish" || POSIX_SHELLS.contains(&executable.as_str());
    let quoted_path = inherited_path.replace('\'', "'\\''");
    let capture = names
        .iter()
        .map(|name| {
            debug_assert!(
                name.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                "unsupported variable name {name}"
            );
            let print = if supports_fallback {
                format!("printenv {name}{or_else}\"$__KILN_PRINTENV\" {name}{or_else}true")
            } else {
                format!("printenv {name} || true")
            };
            format!(
                "printf '%s\\n' '{}'; {print}; printf '%s\\n' '{}'",
                start_marker(name),
                end_marker(name)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let command = if supports_fallback {
        format!("{assignment}{PRINTENV_LOOKUP} '{quoted_path}'); {capture}")
    } else {
        capture
    };
    if DEBUG_TRAP_SHELLS.contains(&executable.as_str()) {
        // OpenBSD ksh exits on `trap - DEBUG`, so it is tried in a subshell first.
        format!("(trap - DEBUG) 2>/dev/null && trap - DEBUG; {command}")
    } else {
        command
    }
}

/// The values printed between the markers; unset or empty names are left out.
pub fn extract_values(output: &str, names: &[&str]) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for name in names {
        let start = start_marker(name);
        let Some(at) = output.find(&start) else {
            continue;
        };
        let rest = &output[at + start.len()..];
        let Some(end) = rest.find(&end_marker(name)) else {
            continue;
        };
        let value = &rest[..end];
        let value = value
            .strip_prefix("\r\n")
            .or_else(|| value.strip_prefix('\n'))
            .unwrap_or(value);
        let value = value
            .strip_suffix("\r\n")
            .or_else(|| value.strip_suffix('\n'))
            .unwrap_or(value);
        if !value.is_empty() {
            values.insert(name.to_string(), value.to_string());
        }
    }
    values
}

/// `preferred`'s entries, then `inherited`'s that aren't already there; empty entries dropped.
pub fn merge_paths(preferred: Option<&str>, inherited: Option<&str>) -> Option<String> {
    let mut merged: Vec<&str> = Vec::new();
    for value in [preferred, inherited].into_iter().flatten() {
        for entry in value.split(':') {
            if !entry.is_empty() && !merged.contains(&entry) {
                merged.push(entry);
            }
        }
    }
    (!merged.is_empty()).then(|| merged.join(":"))
}

/// Entries under an fnm multishell dir that the shell has replaced (T3's `withoutStale`).
fn without_stale(path: Option<&str>, stale: Option<&str>) -> Option<String> {
    let path = path?;
    let Some(stale) = stale else {
        return Some(path.to_string());
    };
    let prefix = format!("{stale}/");
    Some(
        path.split(':')
            .filter(|entry| *entry != stale && !entry.starts_with(&prefix))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

/// What to change in `env` so it matches what the user's terminal would have.
pub fn resolve(
    env: &HashMap<String, String>,
    platform: Platform,
    user_shell: Option<&str>,
    run: &mut Runner<'_>,
) -> Outcome {
    let mut warnings = Vec::new();
    if platform == Platform::Other {
        return Outcome {
            patch: BTreeMap::new(),
            source: Source::Skipped,
            warnings,
        };
    }
    let inherited_path = env.get("PATH").map(String::as_str).unwrap_or("");
    let mut shell_env = BTreeMap::new();
    let mut answered_by = None;
    let mut waited_for_slow_shell = false;
    for shell in shell_candidates(platform, env.get("SHELL").map(String::as_str), user_shell) {
        let args = vec![
            "-ilc".to_string(),
            capture_command(&shell, LOGIN_SHELL_ENV_NAMES, inherited_path),
        ];
        let mut result = run(&shell, &args, LOGIN_SHELL_TIMEOUT);
        if result == Err(ProbeError::TimedOut) && !waited_for_slow_shell {
            waited_for_slow_shell = true;
            warnings.push(format!(
                "login shell {shell} timed out; waiting longer once"
            ));
            result = run(&shell, &args, SLOW_LOGIN_SHELL_TIMEOUT);
        }
        match result {
            Ok(output) => shell_env = extract_values(&output, LOGIN_SHELL_ENV_NAMES),
            Err(error) => {
                warnings.push(format!(
                    "could not read the environment of {shell}: {error}"
                ));
                shell_env.clear();
            }
        }
        if shell_env.contains_key("PATH") {
            answered_by = Some(shell);
            break;
        }
    }

    let launchctl_path = if platform == Platform::MacOs && answered_by.is_none() {
        match run(
            LAUNCHCTL,
            &["getenv".to_string(), "PATH".to_string()],
            LAUNCHCTL_TIMEOUT,
        ) {
            Ok(output) => Some(output.trim().to_string()).filter(|p| !p.is_empty()),
            Err(error) => {
                warnings.push(format!("launchctl getenv PATH: {error}"));
                None
            }
        }
    } else {
        None
    };

    let mut patch = BTreeMap::new();
    let shell_path = shell_env.get("PATH").map(String::as_str);
    let multishell = shell_path.and_then(|_| shell_env.get("FNM_MULTISHELL_PATH"));
    let stale = multishell
        .and_then(|m| env.get("FNM_MULTISHELL_PATH").filter(|old| *old != m))
        .map(String::as_str);
    let preferred = without_stale(shell_path.or(launchctl_path.as_deref()), stale);
    let inherited = without_stale(env.get("PATH").map(String::as_str), stale);
    if let Some(path) = merge_paths(preferred.as_deref(), inherited.as_deref())
        && env.get("PATH") != Some(&path)
    {
        patch.insert("PATH".to_string(), path);
    }

    for name in SHELL_PREFERRED {
        if let Some(value) = shell_env.get(*name) {
            patch.insert(name.to_string(), value.clone());
        }
    }
    for name in FILL_IF_MISSING {
        if env.get(*name).is_none_or(|v| v.is_empty())
            && let Some(value) = shell_env.get(*name)
        {
            patch.insert(name.to_string(), value.clone());
        }
    }
    if ANDROID_SDK_NAMES
        .iter()
        .all(|name| non_empty(env.get(*name)).is_none())
    {
        for name in ANDROID_SDK_NAMES {
            if let Some(value) = non_empty(shell_env.get(*name)) {
                patch.insert(name.to_string(), value.to_string());
            }
        }
    }
    if platform == Platform::MacOs
        && LOCALE_NAMES
            .iter()
            .all(|name| non_empty(env.get(*name)).is_none())
    {
        for name in LOCALE_NAMES {
            if let Some(value) = non_empty(shell_env.get(*name)) {
                patch.insert(name.to_string(), value.to_string());
            }
        }
        if LOCALE_NAMES.iter().all(|name| !patch.contains_key(*name)) {
            patch.insert("LC_CTYPE".to_string(), FALLBACK_LC_CTYPE.to_string());
        }
    }

    let source = match (answered_by, launchctl_path) {
        (Some(shell), _) => Source::LoginShell(shell),
        (None, Some(_)) => Source::Launchctl,
        (None, None) => Source::Inherited,
    };
    Outcome {
        patch,
        source,
        warnings,
    }
}

/// Runs `program args…` detached from our terminal (its own session, so job control can't stop
/// an interactive shell), stdin and stderr closed. Kills its process group on timeout.
pub fn run_command(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<String, ProbeError> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| ProbeError::Failed(format!("could not start: {error}")))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    // A grandchild may keep stdout open after we give up; the reader is then left behind.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                // SAFETY: plain syscall; the child leads its own process group (setsid).
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProbeError::TimedOut);
            }
            Err(error) => return Err(ProbeError::Failed(error.to_string())),
        }
    };
    let bytes = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(1))
        .map_err(|_| ProbeError::TimedOut)?;
    if !status.success() {
        return Err(ProbeError::Failed(format!("exited with {status}")));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The account's login shell from the password database.
pub fn user_login_shell() -> Option<String> {
    // SAFETY: getpwuid returns a pointer into static storage or null; we copy out at once, before
    // any other getpw* call (this runs at startup, single-threaded).
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() || (*entry).pw_shell.is_null() {
            return None;
        }
        let shell = std::ffi::CStr::from_ptr((*entry).pw_shell)
            .to_string_lossy()
            .trim()
            .to_string();
        (!shell.is_empty()).then_some(shell)
    }
}

/// Reads the login-shell environment and sets it on this process.
///
/// # Safety
///
/// Changes the process environment: call it at the start of `main`, before any other thread
/// (tokio, GPUI, logging) exists.
pub unsafe fn hydrate_process_environment() -> Outcome {
    let env: HashMap<String, String> = std::env::vars().collect();
    let outcome = resolve(
        &env,
        Platform::current(),
        user_login_shell().as_deref(),
        &mut run_command,
    );
    for (name, value) in &outcome.patch {
        // SAFETY: the caller guarantees no other thread of theirs runs yet; ours (a stdout reader
        // left behind by a timed-out probe) only blocks in read(2) and never reads the environment.
        unsafe { std::env::set_var(name, value) };
    }
    outcome
}

/// Logs what [`hydrate_process_environment`] did (call once tracing is set up).
pub fn log_outcome(outcome: &Outcome) {
    for warning in &outcome.warnings {
        tracing::warn!("login shell environment: {warning}");
    }
    let path = outcome
        .patch
        .get("PATH")
        .map(String::as_str)
        .unwrap_or("(unchanged)");
    match &outcome.source {
        Source::LoginShell(shell) => {
            tracing::info!("login shell environment from {shell}: PATH={path}")
        }
        Source::Launchctl => tracing::warn!("no login shell answered; PATH from launchctl: {path}"),
        Source::Inherited => {
            tracing::warn!("no login shell answered; keeping the inherited PATH")
        }
        Source::Skipped => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Prints `values` the way the capture script does.
    fn shell_output(values: &[(&str, &str)]) -> String {
        let mut out = String::from("motd noise\n");
        for (name, value) in values {
            out.push_str(&format!(
                "{}\n{value}\n{}\n",
                start_marker(name),
                end_marker(name)
            ));
        }
        out
    }

    #[derive(Default)]
    struct Calls(Vec<(String, Duration)>);

    #[test]
    fn candidates_are_shell_then_user_shell_then_platform_default_without_repeats() {
        assert_eq!(
            shell_candidates(Platform::MacOs, Some("/opt/fish"), Some("/bin/zsh")),
            ["/opt/fish", "/bin/zsh"]
        );
        assert_eq!(
            shell_candidates(Platform::Linux, Some(" "), None),
            ["/bin/bash"]
        );
        assert!(shell_candidates(Platform::Other, None, None).is_empty());
    }

    #[test]
    fn capture_command_matches_t3s_posix_shape() {
        let command = capture_command("/bin/zsh", &["PATH"], "/usr/bin:/it's");
        assert_eq!(
            command,
            "(trap - DEBUG) 2>/dev/null && trap - DEBUG; __KILN_PRINTENV=$(/bin/sh -c 'command -v printenv || { [ -n \"$1\" ] && PATH=\"$1\" command -v printenv; } || printf %s /usr/bin/printenv' kiln '/usr/bin:/it'\\''s'); printf '%s\\n' '__KILN_ENV_PATH_START__'; printenv PATH || \"$__KILN_PRINTENV\" PATH || true; printf '%s\\n' '__KILN_ENV_PATH_END__'"
        );
    }

    #[test]
    fn capture_command_uses_fish_syntax_and_a_plain_fallback_for_unknown_shells() {
        let fish = capture_command("/opt/homebrew/bin/fish", &["PATH"], "/usr/bin");
        assert!(fish.starts_with("set -l __KILN_PRINTENV (/bin/sh"));
        assert!(fish.contains("printenv PATH; or \"$__KILN_PRINTENV\" PATH; or true"));
        assert!(!fish.contains("trap"));
        let other = capture_command("/usr/bin/xonsh", &["PATH"], "/usr/bin");
        assert_eq!(
            other,
            "printf '%s\\n' '__KILN_ENV_PATH_START__'; printenv PATH || true; printf '%s\\n' '__KILN_ENV_PATH_END__'"
        );
    }

    #[test]
    fn extract_reads_between_markers_and_drops_missing_or_empty_values() {
        let output = format!(
            "{}\n/a:/b\n{}\n{}\n{}\r\n{}\n{}\n",
            start_marker("PATH"),
            end_marker("PATH"),
            start_marker("LANG"),
            end_marker("LANG"),
            start_marker("JAVA_HOME"),
            "no end"
        );
        let values = extract_values(&output, &["PATH", "LANG", "JAVA_HOME", "DISPLAY"]);
        assert_eq!(values.len(), 1);
        assert_eq!(values["PATH"], "/a:/b");
    }

    #[test]
    fn merge_puts_preferred_first_and_drops_duplicates_and_empties() {
        assert_eq!(
            merge_paths(Some("/opt/homebrew/bin::/usr/bin"), Some("/usr/bin:/bin")).as_deref(),
            Some("/opt/homebrew/bin:/usr/bin:/bin")
        );
        assert_eq!(merge_paths(None, Some("/bin")).as_deref(), Some("/bin"));
        assert_eq!(merge_paths(None, None), None);
    }

    #[test]
    fn the_login_shell_path_goes_first_and_other_variables_follow_t3s_rules() {
        let inherited = env(&[
            ("SHELL", "/bin/zsh"),
            ("PATH", "/usr/bin:/bin"),
            ("SSH_AUTH_SOCK", "/launchd/sock"),
            ("XDG_SESSION_TYPE", "x11"),
        ]);
        let mut calls = Calls::default();
        let outcome = resolve(&inherited, Platform::Linux, None, &mut |shell, args, t| {
            calls.0.push((shell.to_string(), t));
            assert_eq!(args[0], "-ilc");
            Ok(shell_output(&[
                ("PATH", "/home/u/.local/bin:/usr/bin"),
                ("SSH_AUTH_SOCK", "/shell/sock"),
                ("XDG_SESSION_TYPE", "wayland"),
                ("JAVA_HOME", "/jdk"),
                ("LANG", "C"),
            ]))
        });
        assert_eq!(calls.0, [("/bin/zsh".to_string(), LOGIN_SHELL_TIMEOUT)]);
        assert_eq!(outcome.source, Source::LoginShell("/bin/zsh".into()));
        assert_eq!(
            outcome.patch,
            BTreeMap::from([
                ("PATH".into(), "/home/u/.local/bin:/usr/bin:/bin".into()),
                ("XDG_SESSION_TYPE".into(), "wayland".into()),
                ("JAVA_HOME".into(), "/jdk".into()),
            ])
        );
    }

    #[test]
    fn macos_without_a_locale_takes_the_shells_or_falls_back_to_utf8() {
        let inherited = env(&[("PATH", "/usr/bin")]);
        let with_lang = resolve(&inherited, Platform::MacOs, None, &mut |_, _, _| {
            Ok(shell_output(&[
                ("PATH", "/usr/bin"),
                ("LANG", "en_GB.UTF-8"),
            ]))
        });
        assert_eq!(with_lang.patch["LANG"], "en_GB.UTF-8");
        assert!(!with_lang.patch.contains_key("LC_CTYPE"));
        let without = resolve(&inherited, Platform::MacOs, None, &mut |_, _, _| {
            Ok(shell_output(&[("PATH", "/usr/bin")]))
        });
        assert_eq!(without.patch["LC_CTYPE"], "en_US.UTF-8");
        // The PATH did not change, so it isn't set again.
        assert!(!without.patch.contains_key("PATH"));
    }

    #[test]
    fn a_timeout_is_retried_once_with_the_slow_budget_then_the_next_shell_is_tried() {
        let inherited = env(&[("SHELL", "/bin/zsh"), ("PATH", "/usr/bin")]);
        let mut calls = Calls::default();
        let outcome = resolve(
            &inherited,
            Platform::MacOs,
            Some("/opt/fish"),
            &mut |shell, _, t| {
                calls.0.push((shell.to_string(), t));
                match shell {
                    "/bin/zsh" => Err(ProbeError::TimedOut),
                    "/opt/fish" => Err(ProbeError::TimedOut),
                    LAUNCHCTL => Err(ProbeError::Failed("no PATH".into())),
                    _ => panic!("unexpected {shell}"),
                }
            },
        );
        assert_eq!(
            calls.0,
            [
                ("/bin/zsh".to_string(), LOGIN_SHELL_TIMEOUT),
                ("/bin/zsh".to_string(), SLOW_LOGIN_SHELL_TIMEOUT),
                ("/opt/fish".to_string(), LOGIN_SHELL_TIMEOUT),
                (LAUNCHCTL.to_string(), LAUNCHCTL_TIMEOUT),
            ]
        );
        assert_eq!(outcome.source, Source::Inherited);
        assert_eq!(outcome.warnings.len(), 4);
    }

    #[test]
    fn macos_falls_back_to_launchctl_when_no_shell_prints_a_path() {
        let inherited = env(&[("PATH", "/usr/bin:/bin")]);
        let outcome = resolve(
            &inherited,
            Platform::MacOs,
            None,
            &mut |program, _, _| match program {
                "/bin/zsh" => Ok("garbage without markers".into()),
                LAUNCHCTL => Ok("/opt/homebrew/bin:/usr/bin\n".into()),
                other => panic!("unexpected {other}"),
            },
        );
        assert_eq!(outcome.source, Source::Launchctl);
        assert_eq!(outcome.patch["PATH"], "/opt/homebrew/bin:/usr/bin:/bin");
    }

    #[test]
    fn linux_has_no_launchctl_and_keeps_the_inherited_path_when_every_shell_fails() {
        let inherited = env(&[("PATH", "/usr/bin")]);
        let outcome = resolve(&inherited, Platform::Linux, None, &mut |program, _, _| {
            assert_eq!(program, "/bin/bash");
            Err(ProbeError::Failed("exited with 1".into()))
        });
        assert_eq!(outcome.source, Source::Inherited);
        assert!(outcome.patch.is_empty());
    }

    #[test]
    fn a_replaced_fnm_multishell_dir_is_dropped_from_the_inherited_path() {
        let inherited = env(&[
            ("PATH", "/fnm/old/bin:/usr/bin"),
            ("FNM_MULTISHELL_PATH", "/fnm/old"),
        ]);
        let outcome = resolve(&inherited, Platform::Linux, None, &mut |_, _, _| {
            Ok(shell_output(&[
                ("PATH", "/fnm/new/bin:/usr/bin"),
                ("FNM_MULTISHELL_PATH", "/fnm/new"),
            ]))
        });
        assert_eq!(outcome.patch["PATH"], "/fnm/new/bin:/usr/bin");
        assert_eq!(outcome.patch["FNM_MULTISHELL_PATH"], "/fnm/new");
    }

    #[test]
    fn other_platforms_are_left_alone() {
        let outcome = resolve(&env(&[]), Platform::Other, None, &mut |_, _, _| {
            panic!("nothing runs")
        });
        assert_eq!(outcome.source, Source::Skipped);
        assert!(outcome.patch.is_empty());
    }

    #[test]
    fn a_real_login_shell_prints_its_path_between_the_markers() {
        let shell = "/bin/sh";
        let args = vec![
            "-ilc".to_string(),
            capture_command(shell, &["PATH", "KILN_LOGIN_SHELL_TEST"], "/usr/bin:/bin"),
        ];
        let output = run_command(shell, &args, SLOW_LOGIN_SHELL_TIMEOUT).expect("sh runs");
        let values = extract_values(&output, &["PATH", "KILN_LOGIN_SHELL_TEST"]);
        assert!(
            values.get("PATH").is_some_and(|p| p.contains("/bin")),
            "{output}"
        );
        assert!(!values.contains_key("KILN_LOGIN_SHELL_TEST"));
    }

    #[test]
    fn a_command_that_outlives_its_timeout_is_killed() {
        let started = Instant::now();
        let result = run_command(
            "/bin/sh",
            &["-c".to_string(), "sleep 30".to_string()],
            Duration::from_millis(200),
        );
        assert_eq!(result, Err(ProbeError::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
