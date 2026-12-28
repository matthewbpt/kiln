//! One server per home. A server locks `<home>/server.lock` before it touches anything else there
//! and holds it until it has stopped. The kernel drops the lock with the process, however that
//! ends, so the file itself means nothing: only a held lock does. It is never deleted or replaced,
//! as two servers could then lock two different files.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const LOCK_FILE: &str = "server.lock";

/// The server that holds a home's lock, as it wrote itself into the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub pid: u32,
    /// `None` until it listens, and again once it is stopping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// Another server runs on this home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeInUse {
    pub home: PathBuf,
    /// `None` in the moment before a starting server has written itself down, or while the lock
    /// of one that was killed is on its way out: worth asking again.
    pub holder: Option<Holder>,
}

impl std::fmt::Display for HomeInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is already used by ", self.home.display())?;
        match self.holder {
            Some(Holder {
                pid,
                port: Some(port),
            }) => write!(f, "the server with process ID {pid} on port {port}"),
            Some(Holder { pid, port: None }) => {
                write!(f, "the server with process ID {pid} (starting or stopping)")
            }
            None => write!(f, "another server"),
        }
    }
}

impl std::error::Error for HomeInUse {}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error(transparent)]
    InUse(#[from] HomeInUse),
    #[error("locking {LOCK_FILE}: {0}")]
    Io(#[from] std::io::Error),
}

/// The held lock; dropping it lets the next server in.
#[derive(Debug)]
pub struct HomeLock(File);

impl HomeLock {
    /// Locks `home` (made if missing), or says at once who has it.
    pub fn acquire(home: &Path) -> Result<HomeLock, LockError> {
        std::fs::create_dir_all(home)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(home.join(LOCK_FILE))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(LockError::InUse(HomeInUse {
                    home: home.to_path_buf(),
                    holder: read_holder(&mut file)?,
                }));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        let lock = HomeLock(file);
        lock.write(None)?;
        Ok(lock)
    }

    /// Tells other starts where this server listens.
    pub fn listening_on(&self, port: u16) -> std::io::Result<()> {
        self.write(Some(port))
    }

    /// Tells other starts that this server is ending: they wait for the home rather than look for
    /// it on its port.
    pub fn stopping(&self) -> std::io::Result<()> {
        self.write(None)
    }

    fn write(&self, port: Option<u16>) -> std::io::Result<()> {
        let pid = std::process::id();
        let text = serde_json::to_vec(&Holder { pid, port })?;
        let mut file = &self.0;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&text)
    }
}

/// Whether a server runs on `home`, changing nothing there. Has the lock for an instant when none
/// does, which a start at that very moment waits out.
pub fn in_use(home: &Path) -> std::io::Result<Option<HomeInUse>> {
    let mut file = match File::open(home.join(LOCK_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(None)
        }
        Err(TryLockError::WouldBlock) => Ok(Some(HomeInUse {
            home: home.to_path_buf(),
            holder: read_holder(&mut file)?,
        })),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Whether the last server of `home` ended without shutting down: it crashed, or was killed. One
/// that shut down empties the file. `false` while a server runs, and after the next one's start.
pub fn ended_abruptly(home: &Path) -> std::io::Result<bool> {
    if in_use(home)?.is_some() {
        return Ok(false);
    }
    match std::fs::metadata(home.join(LOCK_FILE)) {
        Ok(file) => Ok(file.len() > 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn read_holder(file: &mut File) -> std::io::Result<Option<Holder>> {
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    // What is written may be cut short, or be a killed server's.
    Ok(serde_json::from_str::<Holder>(&text)
        .ok()
        .filter(|holder| crate::process_alive(holder.pid)))
}

impl Drop for HomeLock {
    fn drop(&mut self) {
        // A server that panics has not shut down: see [`ended_abruptly`].
        if !std::thread::panicking() {
            let _ = self.0.set_len(0);
        }
        // Closing the file would not do: a child between fork and exec has a copy of it.
        let _ = self.0.unlock();
    }
}
