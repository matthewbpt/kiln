//! The lifecycle of provider processes: each starts in its own process group, ends with its
//! whole tree (SIGTERM, a grace period, SIGKILL), and is recorded on disk so that the next run
//! can end what a crash or `kill -9` left behind.
//!
//! A [`Supervisor`] only ever signals processes it started or recorded itself; a recorded one
//! only while its start time and command still match.

mod jobs;
mod os;
mod tree;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

pub use jobs::Processes;
use tree::Tree;

/// How long a launcher script is given to become the program it launches.
const SETTLE: Duration = Duration::from_millis(500);

/// Who a process is, beyond its pid, which the system reuses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    pid: i32,
    group: i32,
    start: u64,
    boot: String,
}

impl Identity {
    fn of(pid: i32) -> Option<Identity> {
        os::read(pid).map(|now| Identity {
            pid,
            group: now.group,
            start: now.start,
            boot: os::boot_id(),
        })
    }

    /// The same process still runs. Its group is not part of that: a shell can move a server.
    fn is_alive(&self) -> bool {
        Identity::of(self.pid).is_some_and(|now| now.start == self.start && now.boot == self.boot)
    }
}

/// A process as recorded: its identity, and what it was running.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Recorded {
    #[serde(flatten)]
    identity: Identity,
    exe: String,
    /// The arguments it was launched with, as a count and a hash: they can hold tokens.
    args: usize,
    args_hash: u64,
}

impl Recorded {
    /// Still the recorded process: same identity, and running the same executable or, for a
    /// launcher script that has since become its interpreter, the same arguments.
    fn matches_live_process(&self) -> bool {
        self.identity.is_alive()
            && Identity::of(self.identity.pid).is_some_and(|now| now.group == self.identity.group)
            && (os::executable(self.identity.pid).as_deref() == Some(self.exe.as_str())
                || (self.args > 0
                    && os::arguments(self.identity.pid).is_some_and(|now| {
                        now.len() >= self.args
                            && hash(&now[now.len() - self.args..]) == self.args_hash
                    })))
    }
}

/// FNV-1a: the same across builds, unlike the standard hasher.
fn hash(args: &[impl AsRef<[u8]>]) -> u64 {
    args.iter()
        .flat_map(|arg| arg.as_ref().iter().copied().chain([0]))
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// One file in the registry: a process and the server that started it.
#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    owner: Identity,
    process: Recorded,
    /// See [`Supervisor::spawn_listening`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    socket: Option<PathBuf>,
}

struct Live {
    pid: i32,
    start: Option<u64>,
    record: Option<PathBuf>,
    socket: Option<PathBuf>,
    /// A dropped [`Supervised`] or an ended [`Watched`] has a thread ending it.
    ending: bool,
}

impl Live {
    fn forget(&self) {
        if let Some(socket) = &self.socket {
            remove_socket(socket);
        }
        if let Some(path) = &self.record {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Default)]
struct State {
    next: u64,
    live: HashMap<u64, Live>,
    closed: bool,
}

#[derive(Default)]
struct Inner {
    registry: Option<PathBuf>,
    state: Mutex<State>,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn forget(&self, id: u64) {
        if let Some(live) = self.state().live.remove(&id) {
            live.forget();
        }
    }
}

/// Starts processes and sees them ended. Clones share it.
#[derive(Clone, Default)]
pub struct Supervisor {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor")
            .field("registry", &self.inner.registry)
            .finish_non_exhaustive()
    }
}

/// Equal when they are the same supervisor.
impl PartialEq for Supervisor {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for Supervisor {}

impl Supervisor {
    /// One that records its processes in `registry`, for [`Supervisor::recover`].
    /// [`Supervisor::default`] records nothing.
    pub fn persistent(registry: PathBuf) -> Self {
        Supervisor {
            inner: Arc::new(Inner {
                registry: Some(registry),
                state: Mutex::default(),
            }),
        }
    }

    /// Starts `command` in a process group of its own. Fails once shut down.
    pub fn spawn(&self, command: &mut Command) -> io::Result<Supervised> {
        self.spawn_listening(command, None)
    }

    /// [`Supervisor::spawn`], for a process that will listen on `socket`, which is alone in a
    /// folder made for it. Both are removed once the process has ended or, after a crash, by
    /// [`Supervisor::recover`].
    pub fn spawn_listening(
        &self,
        command: &mut Command,
        socket: Option<PathBuf>,
    ) -> io::Result<Supervised> {
        command.process_group(0).kill_on_drop(true);
        let program = command.as_std().get_program().to_owned();
        let args: Vec<Vec<u8>> = command
            .as_std()
            .get_args()
            .map(|arg| arg.as_encoded_bytes().to_vec())
            .collect();
        // Held across the spawn, so that a shutdown cannot miss the new process.
        let mut state = self.inner.state();
        if state.closed {
            return Err(io::Error::other("Kiln is shutting down"));
        }
        let child = command.spawn()?;
        let pid = child.id().map_or(0, |pid| pid as i32);
        let start = Identity::of(pid).map(|identity| identity.start);
        let id = self.look_after(&mut state, pid, start, &program, &args, socket);
        drop(state);
        Ok(Supervised {
            child: Some(child),
            id,
            pid,
            inner: self.inner.clone(),
        })
    }

    /// Looks after a program that `start` starts by other means than a [`Command`], such as in
    /// a PTY. The program must lead its own process group, and `start` returns its pid and
    /// whatever else the caller keeps. The caller reaps the program. Fails once shut down.
    pub fn watch<T>(
        &self,
        program: &OsStr,
        args: &[String],
        start: impl FnOnce() -> io::Result<(T, u32)>,
    ) -> io::Result<(T, Watched)> {
        // Held across the start, so that a shutdown cannot miss the new process.
        let mut state = self.inner.state();
        if state.closed {
            return Err(io::Error::other("Kiln is shutting down"));
        }
        let (started, pid) = start()?;
        let pid = pid as i32;
        // One that has already been reaped started at no time that a later owner of its pid
        // could match.
        let start = Identity::of(pid).map_or(0, |identity| identity.start);
        let args: Vec<Vec<u8>> = args.iter().map(|arg| arg.as_bytes().to_vec()).collect();
        let id = self.look_after(&mut state, pid, Some(start), program, &args, None);
        drop(state);
        Ok((
            started,
            Watched {
                id,
                pid,
                inner: self.inner.clone(),
            },
        ))
    }

    /// Records a process that has just started and counts it among the live ones.
    fn look_after(
        &self,
        state: &mut State,
        pid: i32,
        start: Option<u64>,
        program: &OsStr,
        args: &[Vec<u8>],
        socket: Option<PathBuf>,
    ) -> u64 {
        state.next += 1;
        let id = state.next;
        let record = Identity::of(pid).and_then(|identity| {
            let exe = os::executable(pid).unwrap_or_else(|| program.to_string_lossy().into_owned());
            let process = Recorded {
                identity,
                exe,
                args: args.len(),
                args_hash: hash(args),
            };
            self.write(process, socket.clone())
        });
        state.live.insert(
            id,
            Live {
                pid,
                start,
                record,
                socket,
                ending: false,
            },
        );
        // For a launcher script that says nothing before it becomes something else.
        if self.inner.registry.is_some() {
            let inner = Arc::downgrade(&self.inner);
            std::thread::spawn(move || {
                std::thread::sleep(SETTLE);
                if let Some(inner) = inner.upgrade() {
                    refresh(&inner, id);
                }
            });
        }
        id
    }

    /// Writes a process's record; `None` without a registry, or when it cannot be written.
    fn write(&self, process: Recorded, socket: Option<PathBuf>) -> Option<PathBuf> {
        let registry = self.inner.registry.as_ref()?;
        let owner = Identity::of(std::process::id() as i32)?;
        let path = registry.join(format!(
            "{}-{}.json",
            process.identity.pid, process.identity.start
        ));
        let entry = Entry {
            owner,
            process,
            socket,
        };
        match write_private(&path, &entry) {
            Ok(()) => Some(path),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "could not record a process");
                None
            }
        }
    }

    /// `command.output()`, supervised.
    pub async fn output(&self, mut command: Command) -> io::Result<Output> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        self.spawn(&mut command)?.wait_with_output().await
    }

    /// Ends every process still running and refuses to start more. Returns once they are gone.
    pub async fn shutdown(&self) {
        let supervisor = self.clone();
        let _ = tokio::task::spawn_blocking(move || supervisor.end_all()).await;
    }

    fn end_all(&self) {
        let (ids, roots): (Vec<u64>, Vec<(i32, Option<u64>)>) = {
            let mut state = self.inner.state();
            state.closed = true;
            state
                .live
                .iter()
                .filter(|(_, live)| !live.ending)
                .map(|(id, live)| (*id, (live.pid, live.start)))
                .unzip()
        };
        let tree = Tree::of(&roots);
        tree.terminate();
        if tree.finish(|| ()) {
            for id in ids {
                self.inner.forget(id);
            }
        }
        // Those already being ended: their threads know members that only they have seen.
        let started = Instant::now();
        while self.inner.state().live.values().any(|live| live.ending)
            && started.elapsed() < tree::LONGEST_END
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Ends the recorded processes of servers that are gone, if they are still the processes
    /// that were recorded, and clears their records. Returns how many it ended.
    pub async fn recover(&self) -> usize {
        let Some(registry) = self.inner.registry.clone() else {
            return 0;
        };
        tokio::task::spawn_blocking(move || recover(&registry))
            .await
            .unwrap_or(0)
    }

    /// Whether recorded processes run that this supervisor does not look after: those of another
    /// server that still runs, or that [`Supervisor::recover`] could not end.
    pub async fn others_running(&self) -> bool {
        let supervisor = self.clone();
        tokio::task::spawn_blocking(move || {
            let inner = &supervisor.inner;
            let recorded = inner.registry.as_deref().map(entries).unwrap_or_default();
            // After reading the records: one of ours is written before it is counted as live.
            let ours: Vec<_> = inner
                .state()
                .live
                .values()
                .map(|l| l.record.clone())
                .collect();
            recorded.into_iter().any(|(path, entry)| {
                entry.is_some_and(|entry| entry.process.matches_live_process())
                    && !ours.contains(&Some(path))
            })
        })
        .await
        .unwrap_or(false)
    }
}

/// The records in `registry`; `None` for one that cannot be read.
fn entries(registry: &std::path::Path) -> Vec<(PathBuf, Option<Entry>)> {
    let Ok(files) = std::fs::read_dir(registry) else {
        return Vec::new();
    };
    files
        .filter_map(|file| Some(file.ok()?.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .map(|path| {
            let entry = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            (path, entry)
        })
        .collect()
}

fn recover(registry: &std::path::Path) -> usize {
    let mut survivors = Vec::new();
    for (path, entry) in entries(registry) {
        let Some(Entry {
            owner,
            process,
            socket,
        }) = entry
        else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        // That server, or this one, still looks after its process.
        if owner.is_alive() {
            continue;
        }
        if process.matches_live_process() {
            tracing::warn!(pid = process.identity.pid, exe = %process.exe, "ending a process left by an earlier run");
            survivors.push((path, process.identity, socket));
        } else {
            if let Some(socket) = &socket {
                remove_socket(socket);
            }
            let _ = std::fs::remove_file(&path);
        }
    }
    let roots: Vec<_> = survivors
        .iter()
        .map(|(_, identity, _)| (identity.pid, Some(identity.start)))
        .collect();
    let tree = Tree::of(&roots);
    tree.terminate();
    // What could not be ended stays recorded, to be tried again.
    if !tree.finish(|| ()) {
        return 0;
    }
    for (path, _, socket) in &survivors {
        if let Some(socket) = socket {
            remove_socket(socket);
        }
        let _ = std::fs::remove_file(path);
    }
    survivors.len()
}

/// Removes a socket whose process has ended, and its folder. Codex makes the path a link to a
/// socket in a folder of its own, which it can't tidy up when it is killed.
fn remove_socket(path: &std::path::Path) {
    use std::os::unix::fs::FileTypeExt;
    if let Ok(target) = std::fs::read_link(path)
        && target
            .symlink_metadata()
            .is_ok_and(|target| target.file_type().is_socket())
    {
        let _ = std::fs::remove_file(target);
    }
    let _ = std::fs::remove_file(path);
    if let Some(folder) = path.parent() {
        let _ = std::fs::remove_dir(folder);
    }
}

/// Written whole or not at all, readable by the user only.
fn write_private(path: &std::path::Path, entry: &Entry) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(dir) = path.parent() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    std::fs::create_dir_all(dir)?;
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec(entry)?)?;
    std::fs::rename(temporary, path)
}

/// A running process. Dropping it ends its whole tree.
pub struct Supervised {
    child: Option<Child>,
    id: u64,
    pid: i32,
    inner: Arc<Inner>,
}

impl Supervised {
    pub fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("held until drop")
    }

    /// Something that records again what the process runs, without holding it: a launcher
    /// script has become its interpreter by the time it first says something.
    pub fn refresher(&self) -> impl FnOnce() + Send + 'static {
        let (inner, id) = (Arc::downgrade(&self.inner), self.id);
        move || {
            if let Some(inner) = inner.upgrade() {
                refresh(&inner, id);
            }
        }
    }

    /// Like [`Child::wait_with_output`].
    pub async fn wait_with_output(mut self) -> io::Result<Output> {
        async fn read(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut bytes).await?;
            }
            Ok(bytes)
        }
        let child = self.child();
        child.stdin.take();
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let (status, stdout, stderr) = tokio::try_join!(child.wait(), read(stdout), read(stderr))?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

fn refresh(inner: &Inner, id: u64) {
    let state = inner.state();
    let Some(path) = state.live.get(&id).and_then(|live| live.record.as_ref()) else {
        return;
    };
    let entry: Option<Entry> = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    if let Some(mut entry) = entry
        && entry.process.identity.is_alive()
        && let Some(exe) = os::executable(entry.process.identity.pid)
        && exe != entry.process.exe
    {
        entry.process.exe = exe;
        if let Err(error) = write_private(path, &entry) {
            tracing::warn!(%error, "could not update a process record");
        }
    }
}

/// Ends the tree of process `id`: SIGTERM here, and a thread of its own escalates, so no runtime
/// shutting down or task being cancelled can skip the SIGKILL. [`Supervisor::shutdown`] waits for
/// stragglers. `reaped` reaps the process if that is still to be done, and says whether it is.
/// Does nothing when the process is already being ended.
fn end(inner: &Arc<Inner>, id: u64, pid: i32, mut reaped: impl FnMut() -> bool + Send + 'static) {
    let start = match inner.state().live.get_mut(&id) {
        Some(live) if !live.ending => {
            live.ending = true;
            Some(live.start)
        }
        _ => None,
    };
    // A shutdown already ended it, and its pid may be someone else's by now.
    let Some(start) = start else {
        reaped();
        return;
    };
    // The process is not reaped yet, or its group still has members, or its start time tells it
    // from whoever has its pid now.
    let tree = Tree::of(&[(pid, start)]);
    tree.terminate();
    if tree.is_empty() {
        reaped();
        inner.forget(id);
        return;
    }
    let inner = inner.clone();
    std::thread::spawn(move || {
        let gone = tree.finish(|| {
            reaped();
        });
        if gone {
            // Zombies are not members; wait out the reap before the handle goes.
            while !reaped() {
                std::thread::sleep(Duration::from_millis(5));
            }
            inner.forget(id);
        }
    });
}

impl Drop for Supervised {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            end(&self.inner, self.id, self.pid, move || {
                !matches!(child.try_wait(), Ok(None))
            });
        }
    }
}

/// A program looked after for whoever started and reaps it ([`Supervisor::watch`]). Dropping it
/// ends what is left of the program's tree.
pub struct Watched {
    id: u64,
    pid: i32,
    inner: Arc<Inner>,
}

impl Watched {
    /// Starts to end the program's whole tree, and returns.
    pub fn end(&self) {
        end(&self.inner, self.id, self.pid, || true);
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.end();
    }
}
