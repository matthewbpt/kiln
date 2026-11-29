//! Paired-environment records and where they are kept.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Everything needed to reconnect to a paired environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRecord {
    pub environment_id: String,
    pub label: String,
    /// HTTP origin, e.g. `https://host:3773/`. The WebSocket origin is derived from it.
    pub base_url: String,
    /// Bearer access token.
    pub token: String,
}

/// Persistence for [`EnvironmentRecord`]s, keyed by environment id.
pub trait CredentialStore: Send + Sync {
    fn list(&self) -> std::io::Result<Vec<EnvironmentRecord>>;
    fn get(&self, environment_id: &str) -> std::io::Result<Option<EnvironmentRecord>>;
    /// Inserts or replaces.
    fn put(&self, record: &EnvironmentRecord) -> std::io::Result<()>;
    fn remove(&self, environment_id: &str) -> std::io::Result<()>;
}

/// Records in memory only; for tests and throwaway sessions.
#[derive(Default)]
pub struct MemoryCredentialStore {
    records: Mutex<BTreeMap<String, EnvironmentRecord>>,
}

impl CredentialStore for MemoryCredentialStore {
    fn list(&self) -> std::io::Result<Vec<EnvironmentRecord>> {
        Ok(self.records.lock().unwrap().values().cloned().collect())
    }

    fn get(&self, environment_id: &str) -> std::io::Result<Option<EnvironmentRecord>> {
        Ok(self.records.lock().unwrap().get(environment_id).cloned())
    }

    fn put(&self, record: &EnvironmentRecord) -> std::io::Result<()> {
        self.records
            .lock()
            .unwrap()
            .insert(record.environment_id.clone(), record.clone());
        Ok(())
    }

    fn remove(&self, environment_id: &str) -> std::io::Result<()> {
        self.records.lock().unwrap().remove(environment_id);
        Ok(())
    }
}

/// One JSON file per environment under a directory, readable only by the owner.
pub struct FileCredentialStore {
    dir: PathBuf,
}

impl FileCredentialStore {
    /// The directory is created on first write.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        FileCredentialStore { dir: dir.into() }
    }

    fn path(&self, environment_id: &str) -> PathBuf {
        // Environment ids are opaque strings; keep the file name safe.
        let name: String = environment_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.dir.join(format!("{name}.json"))
    }
}

impl CredentialStore for FileCredentialStore {
    fn list(&self) -> std::io::Result<Vec<EnvironmentRecord>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut records = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            match serde_json::from_slice(&std::fs::read(&path)?) {
                Ok(record) => records.push(record),
                // A corrupt record must not hide the others.
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "skipping unreadable credential record")
                }
            }
        }
        records.sort_by(|a: &EnvironmentRecord, b| a.environment_id.cmp(&b.environment_id));
        Ok(records)
    }

    fn get(&self, environment_id: &str) -> std::io::Result<Option<EnvironmentRecord>> {
        match std::fs::read(self.path(environment_id)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn put(&self, record: &EnvironmentRecord) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path(&record.environment_id);
        let tmp = path.with_extension("json.tmp");
        write_private(
            &tmp,
            &serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(tmp, path)
    }

    fn remove(&self, environment_id: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.path(environment_id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str) -> EnvironmentRecord {
        EnvironmentRecord {
            environment_id: id.into(),
            label: format!("label {id}"),
            base_url: "http://127.0.0.1:1/".into(),
            token: "secret".into(),
        }
    }

    fn exercise(store: &dyn CredentialStore) {
        assert_eq!(store.list().unwrap(), vec![]);
        store.put(&record("env-b")).unwrap();
        store.put(&record("env-a")).unwrap();
        let mut updated = record("env-a");
        updated.token = "rotated".into();
        store.put(&updated).unwrap();
        assert_eq!(store.get("env-a").unwrap(), Some(updated.clone()));
        assert_eq!(store.get("nope").unwrap(), None);
        assert_eq!(store.list().unwrap(), vec![updated, record("env-b")]);
        store.remove("env-a").unwrap();
        store.remove("env-a").unwrap();
        assert_eq!(store.list().unwrap(), vec![record("env-b")]);
    }

    #[test]
    fn memory_store_round_trips() {
        exercise(&MemoryCredentialStore::default());
    }

    #[test]
    fn file_store_round_trips_and_keeps_tokens_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path().join("nested"));
        exercise(&store);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("nested/env-b.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn file_store_skips_corrupt_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path());
        store.put(&record("good")).unwrap();
        std::fs::write(dir.path().join("bad.json"), "{not json").unwrap();
        assert_eq!(store.list().unwrap(), vec![record("good")]);
    }

    #[test]
    fn odd_environment_ids_cannot_escape_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path().join("creds"));
        store.put(&record("../../evil")).unwrap();
        assert!(!dir.path().join("evil.json").exists());
        assert_eq!(store.get("../../evil").unwrap(), Some(record("../../evil")));
    }
}
