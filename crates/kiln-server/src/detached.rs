//! The server as a process of its own, started by the desktop app and left running when the app
//! quits (Kiln-only).
//!
//! The app's side is [`DetachedServer`]. The server's side is `kiln-server serve --started-by-app`,
//! which starts with [`begin`]: it reports a failed start to the app, and writes its own log.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, RawFd};
use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context as _;
use tokio::sync::watch;

use crate::control::StopRequests;
use crate::home_lock::HomeLock;
use crate::image_copy::{self, ImageCopy};

/// `serve`: the desktop app started this server, and may control it.
pub(crate) const STARTED_BY_APP: &str = "started-by-app";
/// `serve`: stop once standard input closes.
pub(crate) const STOP_WITH_STDIN: &str = "stop-with-stdin";

/// How long a server has to stop: longer than a shutdown takes.
const END_WAIT: Duration = Duration::from_secs(30);
/// And once it has been told to end its providers and leave the rest.
const HURRIED_END_WAIT: Duration = Duration::from_secs(10);

/// The log of the server the app started.
pub fn log_file(home: &Path) -> PathBuf {
    home.join("logs/server.log")
}

/// The log of the one before.
pub fn previous_log_file(home: &Path) -> PathBuf {
    home.join("logs/server.previous.log")
}

#[derive(Debug, Clone)]
pub struct StartOptions {
    /// `kiln-server`. If it is in the AppImage that `env` is of, a copy in the home is started, as
    /// the image's files go away with the app.
    pub program: PathBuf,
    pub home: PathBuf,
    /// The bind address.
    pub host: String,
    /// `0` picks a free one.
    pub port: u16,
    /// Built-in Tailscale, under this device name. `None`: off.
    pub tailscale_hostname: Option<String>,
    /// What the server's environment is made from: it adds the login shell's, as it is then. So
    /// this should not hold what an earlier read of the login shell gave. `None`: this process's.
    pub env: Option<Vec<(OsString, OsString)>>,
    /// The server stops when this process ends, in whatever way, or calls [`DetachedServer::end`].
    pub ends_with_starter: bool,
}

/// A server process that this one started. Dropping it leaves the server running, unless that
/// [ends with its starter](StartOptions::ends_with_starter).
pub struct DetachedServer {
    pid: u32,
    exited: watch::Receiver<Option<ExitStatus>>,
    ends_with_starter: bool,
    /// The server stops when this closes. `None`: not tied to this process, or closed already.
    tie: Mutex<Option<ChildStdin>>,
    /// What the server said before it had its log, and why it could not start.
    said: File,
    _copy: Option<ImageCopy>,
}

impl DetachedServer {
    /// Starts the process. Whether it goes on to serve shows in `server-runtime.json`, or in
    /// [`Self::watch_exit`] and [`Self::failure`]: it ends by itself when another server has the
    /// home.
    pub fn start(options: &StartOptions) -> std::io::Result<DetachedServer> {
        // A file, not a pipe: the server may outlive this process.
        let said = tempfile::tempfile()?;
        let home = std::path::absolute(&options.home)?;
        let own_env = || std::env::vars_os().collect();
        let mut env = options.env.clone().unwrap_or_else(own_env);
        let copy = image_copy::prepare(&home, &options.program, &mut env)?;
        let program = copy.as_ref().map_or(&options.program, |copy| &copy.program);
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(env)
            .arg("--home")
            .arg(&home)
            .args(["serve", "--host", &options.host])
            .args(["--port", &options.port.to_string()])
            .arg(format!("--{STARTED_BY_APP}"))
            .stdin(Stdio::null())
            .stdout(said.try_clone()?)
            .stderr(said.try_clone()?);
        if let Some(name) = &options.tailscale_hostname {
            command.args(["--tailscale", "--tailscale-hostname", name]);
        }
        if options.ends_with_starter {
            command
                .arg(format!("--{STOP_WITH_STDIN}"))
                .stdin(Stdio::piped());
        }
        let open = open_descriptors();
        // Its own session: the terminal the app was started from can close, or send Ctrl-C.
        // SAFETY: setsid and fcntl are async-signal-safe and touch no memory.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Nothing the app was started with: an AppImage stays mounted while its runtime's
                // pipe and folder are open. What the app opened since closes by itself.
                for inherited in &open {
                    libc::fcntl(*inherited, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
        let mut child = spawn(&mut command)?;
        let tie = Mutex::new(child.stdin.take());
        let pid = child.id();
        let (exit, exited) = watch::channel(None);
        // Waited for at once, or a server that stopped would still count as a running process.
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                exit.send_replace(Some(status));
            }
        });
        Ok(DetachedServer {
            pid,
            exited,
            ends_with_starter: options.ends_with_starter,
            tie,
            said,
            _copy: copy,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// How the process ended, once it has.
    pub fn exited(&self) -> Option<ExitStatus> {
        *self.exited.borrow()
    }

    /// Follows [`Self::exited`].
    pub fn watch_exit(&self) -> watch::Receiver<Option<ExitStatus>> {
        self.exited.clone()
    }

    /// Why a server that has ended could not start, in one line.
    pub fn failure(&self) -> String {
        let mut said = Vec::new();
        let mut at = 0;
        let mut part = [0; 4096];
        while let Ok(read @ 1..) = self.said.read_at(&mut part, at) {
            said.extend_from_slice(&part[..read]);
            at += read as u64;
        }
        let said = String::from_utf8_lossy(&said);
        let lines: Vec<&str> = said.split_whitespace().collect();
        match (lines.is_empty(), self.exited()) {
            (false, _) => lines.join(" "),
            (true, Some(status)) => format!("it ended unexpectedly ({status})"),
            (true, None) => "it is still running".to_owned(),
        }
    }

    /// It was started to [end with this process](StartOptions::ends_with_starter).
    pub fn ends_with_starter(&self) -> bool {
        self.ends_with_starter
    }

    /// Stops a server that [ends with its starter](StartOptions::ends_with_starter), and its
    /// providers, and waits for that. Whether it has ended; any other server is left alone.
    pub async fn end(&self) -> bool {
        let tie = self.tie.lock().unwrap().take();
        if tie.is_none() {
            return self.exited().is_some();
        }
        drop(tie);
        if self.ended_within(END_WAIT).await {
            return true;
        }
        tracing::warn!(pid = self.pid, "the server is slow to stop; hurrying it");
        // SAFETY: plain syscall. The process has not ended, so the ID is still its own.
        unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGTERM) };
        self.ended_within(HURRIED_END_WAIT).await
    }

    async fn ended_within(&self, patience: Duration) -> bool {
        let mut exited = self.exited.clone();
        let ended = exited.wait_for(Option::is_some);
        tokio::time::timeout(patience, ended).await.is_ok()
    }
}

/// What this process has open, besides its standard input and output.
fn open_descriptors() -> Vec<RawFd> {
    let Ok(open) = std::fs::read_dir("/dev/fd") else {
        // Up to the one that an AppImage's runtime keeps its folder open as.
        return (3..1024).collect();
    };
    open.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|descriptor| *descriptor > libc::STDERR_FILENO)
        .collect()
}

/// Starts it, waiting out a child of another thread that was forked while a copy of the server was
/// written: until that child runs its own program, it has the copy open for writing too.
fn spawn(command: &mut Command) -> std::io::Result<Child> {
    let mut tries = 0;
    loop {
        match command.spawn() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

/// A server that has the home and writes to its own log, but has not opened anything yet.
pub(crate) struct Startup {
    pub lock: HomeLock,
    app: File,
}

/// Takes the home, then sends this process's output to its log. In that order, as the log of a
/// server that already has the home must stay. Until then errors go to the app.
pub(crate) fn begin(home: &Path) -> anyhow::Result<Startup> {
    image_copy::hold_own(home).context("keeping the copy of the server that this runs from")?;
    let lock = crate::cli::wait_for_home(home)?;
    let app = File::from(std::io::stderr().as_fd().try_clone_to_owned()?);
    let path = log_file(home);
    let log = new_log(home, &path).with_context(|| format!("writing {}", path.display()))?;
    for output in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: both are open; a process's own output is there to be redirected.
        if unsafe { libc::dup2(log.as_raw_fd(), output) } == -1 {
            return Err(std::io::Error::last_os_error()).context("redirecting the output");
        }
    }
    Ok(Startup { lock, app })
}

fn new_log(home: &Path, path: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(home.join("logs"))?;
    match std::fs::rename(path, previous_log_file(home)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

impl Startup {
    /// Where to tell the app why the start failed.
    pub fn app(&self) -> std::io::Result<File> {
        self.app.try_clone()
    }
}

pub(crate) fn report(mut app: &File, error: &anyhow::Error) {
    let _ = write!(app, "{error:#}");
}

/// Asks this server to stop once standard input closes, which it does with the app, however that
/// ends. Reads on a plain thread, so that the read can't hold up the server's own exit.
pub(crate) fn stop_with_stdin() -> StopRequests {
    let (gone, asked) = watch::channel(false);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut ignored = [0; 64];
        loop {
            match stdin.read(&mut ignored) {
                Ok(1..) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => break,
            }
        }
        gone.send_replace(true);
    });
    StopRequests(asked)
}
