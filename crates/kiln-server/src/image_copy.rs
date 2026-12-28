//! The copy of `kiln-server` that an AppImage's app starts (Kiln-only). The image's files are there
//! only while the app runs, and the server goes on after it.
//!
//! Copies are in `<home>/server-copies`, named after their content. Whoever needs one holds a shared
//! lock on it: the app that starts a server from it, and that server. A copy that nobody holds goes
//! when the next server starts. `lock` there keeps two apps from preparing copies at the same time.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

const PREFIX: &str = "kiln-server-";
const PARTIAL: &str = "partial";
/// What an AppImage's runtime sets. Programs take these to be about themselves.
const RUNTIME_VARIABLES: [&str; 4] = ["APPIMAGE", "APPDIR", "ARGV0", "OWD"];

fn folder(home: &Path) -> PathBuf {
    home.join("server-copies")
}

/// What to start instead of the program in the image.
pub(crate) struct ImageCopy {
    pub program: PathBuf,
    /// Keeps the copy.
    _held: File,
}

/// The image `program` is in, if it is in one.
fn image_of(program: &Path, env: &[(OsString, OsString)]) -> Option<PathBuf> {
    let (_, image) = env.iter().find(|(name, _)| name == "APPDIR")?;
    let image = Path::new(image);
    let inside = !image.as_os_str().is_empty()
        && program
            .canonicalize()
            .ok()?
            .starts_with(image.canonicalize().ok()?);
    inside.then(|| image.to_path_buf())
}

/// Copies `program` if it is in an AppImage, and takes the image out of `env`. Deletes the copies
/// that nobody needs any more, also when the app is no longer an AppImage.
pub(crate) fn prepare(
    home: &Path,
    program: &Path,
    env: &mut Vec<(OsString, OsString)>,
) -> std::io::Result<Option<ImageCopy>> {
    let folder = folder(home);
    let Some(image) = image_of(program, env) else {
        if folder.exists()
            && let Err(error) = lock_folder(&folder).and_then(|_lock| clean(&folder, None))
        {
            tracing::warn!(%error, "could not delete old copies of the server");
        }
        return Ok(None);
    };
    leave_image(env, &image);

    let _lock = lock_folder(&folder)?;
    let mut source = File::open(program)?;
    let name = format!("{PREFIX}{}", digest(&mut source)?);
    let copy = folder.join(&name);
    if !copy.exists() {
        source.rewind()?;
        let partial = folder.join(PARTIAL);
        let _ = std::fs::remove_file(&partial);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&partial)?;
        std::io::copy(&mut source, &mut file)?;
        // Before it has its name, which says that it is whole.
        file.sync_all()?;
        std::fs::rename(&partial, &copy)?;
    }
    let held = File::open(&copy)?;
    held.lock_shared()?;
    if let Err(error) = clean(&folder, Some(name.as_ref())) {
        tracing::warn!(%error, "could not delete old copies of the server");
    }
    Ok(Some(ImageCopy {
        program: copy,
        _held: held,
    }))
}

fn lock_folder(folder: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(folder)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(folder.join("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn digest(file: &mut File) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    let mut part = vec![0; 1 << 16];
    loop {
        match file.read(&mut part)? {
            0 => return Ok(hex::encode(&hash.finalize()[..16])),
            read => hash.update(&part[..read]),
        }
    }
}

/// Deletes every copy but `keep` that nobody holds. The folder is locked, so nobody is about to.
fn clean(folder: &Path, keep: Option<&OsStr>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_copy = name.as_encoded_bytes().starts_with(PREFIX.as_bytes());
        if is_copy && Some(&*name) != keep && File::open(entry.path())?.try_lock().is_ok() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Drops what the image's runtime and its `AppRun` put into the environment.
fn leave_image(env: &mut Vec<(OsString, OsString)>, image: &Path) {
    env.retain(|(name, _)| !RUNTIME_VARIABLES.iter().any(|variable| name == variable));
    for (name, value) in env {
        if name == "PATH" {
            let kept = std::env::split_paths(value).filter(|entry| !entry.starts_with(image));
            if let Ok(path) = std::env::join_paths(kept.collect::<Vec<_>>()) {
                *value = path;
            }
        }
    }
}

/// Called by the server: if it runs from a copy, that stays until this process ends.
pub(crate) fn hold_own(home: &Path) -> std::io::Result<()> {
    let program = std::env::current_exe()?.canonicalize()?;
    let Ok(folder) = folder(home).canonicalize() else {
        return Ok(());
    };
    if program.starts_with(folder) {
        let copy = File::open(program)?;
        copy.lock_shared()?;
        std::mem::forget(copy);
    }
    Ok(())
}
